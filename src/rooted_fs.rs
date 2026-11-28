#[cfg(all(unix, feature = "acl"))]
mod acl_state;
mod directory;
#[cfg(unix)]
mod namespace;
#[cfg(not(unix))]
#[path = "rooted_fs/namespace/unsupported.rs"]
mod namespace;
pub use namespace::DestinationNamespace;
mod file_metadata;
pub(crate) use file_metadata::MetadataObservation;
mod metadata;
#[cfg(all(unix, feature = "acl"))]
use acl_state::{acl_matches_fd, apply_acl_fd, desired_acl_entries, read_acl_entries_fd};
mod group;
#[cfg(unix)]
mod group_links;
pub(crate) use group::{RootedFinalizedGroup, RootedStagedGroup};
pub mod backup;
#[cfg(all(test, unix))]
mod group_tests;
#[cfg(unix)]
pub mod local_source_effects;
mod retained_metadata;
#[cfg(unix)]
use local_source_effects::{SourceEffect, SourceEffectKind};
mod capture_effects;
pub mod operand;
mod publication;
#[cfg(unix)]
mod source_activity;
#[cfg(unix)]
mod source_observations;
mod source_policy;
pub(crate) mod source_read;
mod staging;
#[cfg(unix)]
pub(crate) mod storage_identity;
mod symlink;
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

    #[error("--remove-source-files does not support followed SOURCE names: {0}")]
    SourceFollowRemovalUnsupported(PathBuf),

    #[error("source name has no original scanner observation: {0}")]
    SourceUnobserved(PathBuf),

    #[error("source work cut off by an already detected native source race")]
    SourceRaceCutoff,

    #[error("source observation catalogue is terminal")]
    SourceCatalogueTerminal,

    #[error("source IO admission is terminal")]
    SourceActivityTerminal,

    #[error("local SOURCE requires operator provenance captured at original acquisition")]
    SourceOperatorUncaptured,

    #[error("source protection inventory requires a completed scan")]
    SourceInventoryIncomplete,

    #[error("LOCAL destination effect cannot be proved independent of original SOURCE under strict root confinement: {0}")]
    SourceEffectUnqualified(PathBuf),

    #[error("source reference does not bind this original catalogue/path")]
    SourceReferenceMismatch,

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

    #[error("private staging entry changed at {0}; refusing publication or unowned cleanup")]
    StagingEntryChanged(PathBuf),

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
    #[cfg(unix)]
    local_source_effects: Option<local_source_effects::LocalSourceEffects>,
    // Local source runs reject a divergent configured name as well as retaining
    // the FD. Negotiated remote roots instead intentionally survive relocation.
    source_path_continuity: bool,
    #[cfg(unix)]
    direct_source_address: bool,
    #[cfg(unix)]
    source_observations: Arc<std::sync::Mutex<source_observations::CatalogueState>>,
    #[cfg(unix)]
    source_activity: Arc<source_activity::Activity>,
    // Clones retain their run's proof; beginning another run never rebinds them.
    #[cfg(unix)]
    destination_namespace: Option<namespace::Shared>,
    namespace_qualification_required: bool,
    #[cfg(unix)]
    verify_destination_address: bool,
    #[cfg(unix)]
    staging_pool: Option<Arc<staging::Pool>>,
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
    retirement: Arc<std::sync::Mutex<RetirementLineage>>,
}

#[derive(Clone)]
enum RootedMutationAdmission {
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
    fn verify(&self) -> Result<()> {
        let changed = || RootedFsError::CopySourceChanged(self.path.to_path_buf());
        let actual = crate::endpoint::local_identity::identity_for_metadata(&self.file.metadata()?);
        let named = stat_at_optional(self.parent.as_raw_fd(), &self.leaf)?
            .and_then(|stat| identity_from_stat(&stat));
        let expected = self
            .rooted
            .retired_destination_identity_blocking(self.expected)?;
        if actual != Some(expected) || named != Some(expected) {
            return Err(changed());
        }
        let (parent, _) = self
            .rooted
            .open_parent_blocking(self.path)
            .map_err(|_| changed())?;
        let current = stat_fd(parent.as_raw_fd())?;
        let held = stat_fd(self.parent.as_raw_fd())?;
        if current.st_dev != held.st_dev || current.st_ino != held.st_ino {
            return Err(changed());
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
                return Err(RootedFsError::CopySourceChanged(self.path.to_path_buf()));
            }
            let mode = metadata.permissions().mode() & 0o7777;
            let nanos = u32::try_from(metadata.mtime_nsec())
                .map_err(|_| RootedFsError::TimestampOutOfRange)?;
            let modified = Timestamp::new(metadata.mtime(), nanos)
                .map_err(|_| RootedFsError::TimestampOutOfRange)?;
            use std::io::Read;
            let copied = std::io::copy(&mut (&self.file).take(metadata.len()), staged.file_mut())?;
            if copied != metadata.len() {
                return Err(RootedFsError::CopySourceChanged(self.path.to_path_buf()));
            }
            staged.apply_metadata_blocking(Some(mode), Some(modified))?;
            staged.prepare_publication_blocking()?;
            // Validate the same held file and path after copying, before
            // publishing over an existing backup. The final check/rename is
            // not an atomic compare-and-swap against concurrent writers.
            self.verify()
        };
        if let Err(operation) = prepare() {
            return Err(staged.namespace.abort_after(operation));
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
    Published,
    /// Cleanup ownership was explicitly released; an error may retain artifacts.
    Released,
}

struct RootedNamespaceTransaction {
    #[cfg(all(test, unix))]
    publication_pause: Option<PublicationPause>,
    rooted: RootedFs,
    expected_destination: HeldDestinationExpectation,
    // Only explicit original absence plus a genuinely created staging inode
    // is independent of OLD retirement. Visible-inode aliases never qualify.
    #[cfg(unix)]
    independent_publication: bool,
    #[cfg(unix)]
    parent_fd: Arc<OwnedFd>,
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
    private_creation: local_source_effects::PrivateCreationAdmission,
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
    strict_cleanup: bool,
    #[cfg(unix)]
    group_links: Option<Arc<std::sync::Mutex<group_links::GroupLinks>>>,
    #[cfg(unix)]
    group_private_link: Option<group_links::PrivateLink>,
    // Backup-only spelling proof supplements SnapshotAtOpen, including late
    // same-inode case/normalization renames that identity cannot detect.
    backup_address: bool,
    disposition: NamespaceDisposition,
}

impl std::fmt::Debug for RootedStagedFile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RootedStagedFile")
            .field("disposition", &self.namespace.disposition)
            .finish_non_exhaustive()
    }
}

impl RootedStagedFile {
    #[cfg(all(test, unix))]
    pub(crate) fn pause_publication(&mut self, pause: PublicationPause) {
        self.namespace.publication_pause = Some(pause);
    }

    pub fn file_mut(&mut self) -> &mut File {
        &mut self.file
    }

    /// Duplicate the held descriptor for the async writer adapter. The
    /// duplicate refers to the same inode and open-file description; this
    /// transaction owner remains responsible for metadata and publication.
    pub fn try_clone_file(&self) -> Result<File> {
        Ok(self.file.try_clone()?)
    }

    #[cfg(unix)]
    fn observe_original_file(&self) -> Result<VerifiedObservation> {
        let observed = self.namespace.observe_staging()?;
        if !staging::same_observation(&observed.stat, &stat_fd(self.file.as_raw_fd())?) {
            return Err(RootedFsError::StagingEntryChanged(
                self.namespace.destination_path.clone(),
            ));
        }
        Ok(observed)
    }

    /// Hash staged bytes through the already-open descriptor so restrictive
    /// final permissions do not prevent verification before commit.
    pub fn staged_hash_blocking(&mut self) -> Result<blake3::Hash> {
        #[cfg(unix)]
        {
            use std::io::{Seek, SeekFrom};
            let before = self.observe_original_file()?;
            let size = u64::try_from(before.stat.st_size).map_err(|_| {
                RootedFsError::StagingEntryChanged(self.namespace.destination_path.clone())
            })?;
            let path = RelativePath::new(self.namespace.destination_path.clone())
                .map_err(|_| RootedFsError::InvalidRelativePath)?;
            self.file.seek(SeekFrom::Start(0))?;
            let hash = crate::endpoint::existing::hash_observed_bytes(&mut self.file, size, &path)
                .map_err(|error| match error {
                    crate::endpoint::existing::ExistingDestinationError::Io(error) => {
                        RootedFsError::Io(error)
                    }
                    _ => {
                        RootedFsError::StagingEntryChanged(self.namespace.destination_path.clone())
                    }
                })?;
            self.namespace.sealed = Some(before);
            self.observe_original_file()?;
            self.file.seek(SeekFrom::End(0))?;
            Ok(blake3::Hash::from_bytes(hash))
        }
        #[cfg(not(unix))]
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Retain the original FD/name observation after preparation, even when no
    /// content hash was requested. A prior verification seal cannot be refreshed.
    pub fn prepare_publication_blocking(&mut self) -> Result<()> {
        #[cfg(unix)]
        {
            let observed = self.observe_original_file()?;
            self.namespace.sealed.get_or_insert(observed);
            Ok(())
        }
        #[cfg(not(unix))]
        {
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// Apply requested regular-file metadata to the still-private staging inode.
    /// This is intentionally performed before `commit`, so a metadata failure
    /// cannot expose a newly reconstructed file with temporary permissions.
    pub fn apply_metadata_blocking(
        &mut self,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
    ) -> Result<()> {
        #[cfg(unix)]
        {
            self.validate_private_source_effect_blocking()?;
            apply_fd_metadata(self.file.as_raw_fd(), unix_mode, modified)
        }
        #[cfg(not(unix))]
        {
            let _ = (unix_mode, modified);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// Prepare native metadata on the original private inode in one order:
    /// xattrs -> mode/time -> ACL -> explicit mode proof. Xattrs can contain a
    /// native ACL, so they must not run after the intended mode is established.
    /// Never repair an ACL/mode conflict by chmod after applying the ACL.
    pub(crate) fn apply_preservation_blocking(
        &mut self,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
        xattrs: Option<&[(OsString, Vec<u8>)]>,
        acl: Option<&str>,
    ) -> Result<()> {
        #[cfg(unix)]
        {
            let preservation = MetadataPreservation {
                xattrs,
                acl,
                bsd_flags: None,
            };
            preservation.validate()?;
            self.validate_private_source_effect_blocking()?;
            preservation.apply(&self.file, unix_mode, modified)
        }
        #[cfg(not(unix))]
        {
            let _ = (unix_mode, modified, xattrs, acl);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// Publish atomically through the namespace owner. This is not a power-loss
    /// durability guarantee: no parent-directory persistence ordering is provided.
    pub fn commit(self) -> Result<RootedPublishedFile> {
        self.commit_prepared(None, || Ok(()))
    }

    /// Cancellation may reject admission, but cannot revoke a native commit
    /// already admitted. The namespace owner acquires admission after validation.
    pub(crate) fn commit_with_admission(
        self,
        admission: &Arc<PublicationAdmission>,
    ) -> Result<RootedPublishedFile> {
        self.commit_prepared(Some(Arc::clone(admission)), || Ok(()))
    }

    fn commit_prepared(
        mut self,
        admission: Option<Arc<PublicationAdmission>>,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<RootedPublishedFile> {
        let path = RelativePath::new(self.namespace.destination_path.clone())
            .map_err(|_| RootedFsError::InvalidRelativePath)?;
        let observed = self.publish_prepared_blocking(admission.as_deref(), validate_source)?;
        RootedPublishedFile::from_committed(
            self.file,
            self.namespace.rooted.clone(),
            path,
            admission,
            observed,
        )
    }

    fn publish_prepared_blocking(
        &mut self,
        admission: Option<&PublicationAdmission>,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<VerifiedObservation> {
        #[cfg(unix)]
        if self.namespace.sealed.is_none() {
            if let Err(operation) = self.prepare_publication_blocking() {
                return Err(self.namespace.abort_after(operation));
            }
        }
        // Preparation just checked both descriptors and the private binding.
        // The namespace owner checks the same seal again after admission.
        self.namespace
            .commit_sealed_in_place(admission, validate_source)
    }

    /// Publish and return the completion proof when no post-publication setters
    /// are needed. The successful commit's closing walk has just revalidated
    /// the exact held parent; verify the leaf there without reopening ancestry.
    #[cfg(unix)]
    pub(crate) fn commit_finalized_blocking(
        mut self,
        admission: &PublicationAdmission,
    ) -> Result<PublishedFileProof> {
        let path = RelativePath::new(self.namespace.destination_path.clone())
            .map_err(|_| RootedFsError::InvalidRelativePath)?;
        let observed = self.publish_prepared_blocking(Some(admission), || Ok(()))?;
        let identity = publication::verify_file_binding_at(
            &self.file,
            &self.namespace.parent_fd,
            &self.namespace.destination_name,
            &path,
            &observed.stat,
        )
        .map_err(|error| RootedFsError::CommittedFinalizationFailed {
            path: path.as_path().to_path_buf(),
            reason: error.to_string(),
        })?;
        Ok(PublishedFileProof { path, identity })
    }

    /// Explicitly abort and report cleanup failures rather than relying on Drop.
    pub fn abort(self) -> Result<()> {
        self.namespace.abort()
    }
}

impl RootedNamespaceTransaction {
    #[cfg(all(test, unix))]
    fn pause_publication(&mut self, point: PublicationPausePoint) {
        if self
            .publication_pause
            .as_ref()
            .is_some_and(|pause| pause.point == point)
        {
            let pause = self.publication_pause.take().unwrap();
            let _ = pause.reached.send(());
            // Bound failed-test cleanup as well: never strand a native worker.
            let _ = pause
                .resume
                .recv_timeout(std::time::Duration::from_secs(15));
        }
    }

    fn commit(self) -> Result<VerifiedObservation> {
        self.commit_prepared(None, || Ok(()))
    }

    #[cfg(unix)]
    fn commit_checked(
        self,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<VerifiedObservation> {
        self.commit_prepared(None, validate_source)
    }

    fn commit_prepared(
        mut self,
        admission: Option<&PublicationAdmission>,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<VerifiedObservation> {
        self.commit_prepared_in_place(admission, validate_source)
    }

    // Group publication keeps this owner until it has propagated verified own
    // namespace observations, including an abort's link-count decrement.
    fn commit_prepared_in_place(
        &mut self,
        admission: Option<&PublicationAdmission>,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<VerifiedObservation> {
        #[cfg(unix)]
        if let Err(operation) = self.seal_staging() {
            return Err(self.abort_after(operation));
        }
        self.commit_sealed_in_place(admission, validate_source)
    }

    fn commit_sealed_in_place(
        &mut self,
        admission: Option<&PublicationAdmission>,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<VerifiedObservation> {
        match self.commit_blocking(admission, validate_source) {
            Err(operation) if self.disposition == NamespaceDisposition::Owned => {
                Err(self.abort_after(operation))
            }
            Err(operation) => Err(operation),
            Ok(()) => self
                .sealed
                .ok_or_else(|| RootedFsError::CommittedFinalizationFailed {
                    path: self.destination_path.clone(),
                    reason: "publication lost its prepared staging observation".into(),
                }),
        }
    }

    fn abort(mut self) -> Result<()> {
        self.abort_blocking()
    }

    fn abort_after(&mut self, operation: RootedFsError) -> RootedFsError {
        match self.abort_blocking() {
            Ok(()) => operation,
            Err(abort) => RootedFsError::StagingOperationAbortFailed {
                operation: operation.to_string(),
                abort: abort.to_string(),
            },
        }
    }

    #[cfg(unix)]
    fn abort_blocking(&mut self) -> Result<()> {
        let remove_file = self
            .remove_owned_contents()
            .and_then(|removed| {
                if removed && self.strict_cleanup {
                    self.advance_staging(-1)?;
                }
                Ok(())
            })
            .err();
        let remove_dir = if remove_file.is_none() {
            self.release_private_directory_blocking().err()
        } else {
            self.remove_private_directory_blocking().err()
        };
        if remove_file.is_none() && remove_dir.is_none() {
            if self.disposition != NamespaceDisposition::Published {
                self.disposition = NamespaceDisposition::Released;
            }
            return Ok(());
        }
        Err(RootedFsError::StagingAbortFailed {
            file: remove_file.map(|error| error.to_string()),
            directory: remove_dir.map(|error| error.to_string()),
        })
    }

    #[cfg(unix)]
    fn remove_private_directory_blocking(&self) -> Result<()> {
        if self.shared_staging_directory {
            // The shared root staging directory is removed once in drain_staging.
            return Ok(());
        }
        self.verify_private_cleanup_parent_blocking()?;
        remove_owned_staging_dir_at(
            self.staging_parent_fd.as_raw_fd(),
            self.staging_dir_fd.as_raw_fd(),
            &self.staging_dir_name,
        )
    }

    #[cfg(not(unix))]
    fn abort_blocking(&mut self) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    fn commit_blocking(
        &mut self,
        admission: Option<&PublicationAdmission>,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<()> {
        self.rooted.require_writable()?;
        // Own the session reference outside `self`: the permit covers cleanup
        // too, without borrowing the transaction that native publication mutates.
        let session_admission = match &self.rooted.mutation_admission {
            RootedMutationAdmission::Session(admission) => Some(Arc::clone(admission)),
            _ => None,
        };
        let run_admission = self.rooted.run_admission.clone();
        let retirement = Arc::clone(&self.rooted.retirement);
        // Only blocking workers acquire this lock; cancellation closes its
        // independent atomic admission state without waiting for native I/O.
        // Ordinary single-link regular-file updates on a clean lineage neither
        // consult nor record alias ancestry and can publish concurrently.
        let ordinary_update = self.rooted.verify_destination_address
            && self.rooted.local_source_effects.is_none()
            && self.group_links.is_none()
            && !self.backup_address
            && !self.strict_cleanup
            && matches!(
                self.expected_destination,
                HeldDestinationExpectation::Unchanged(_)
            );
        let mut lineage =
            if self.independent_publication {
                None
            } else if ordinary_update {
                let clean = {
                    let guard = retirement
                        .lock()
                        .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
                    guard.is_clean()
                };
                if clean {
                    if let (
                        HeldDestinationExpectation::Unchanged(expected),
                        Some(dest_stat),
                        Some(staged_stat),
                    ) = (
                        self.expected_destination,
                        stat_at_optional(self.parent_fd.as_raw_fd(), &self.destination_name)?,
                        stat_at_optional(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?,
                    ) {
                        if dest_stat.st_mode & libc::S_IFMT == libc::S_IFREG
                            && dest_stat.st_nlink == 1
                            && staged_stat.st_mode & libc::S_IFMT == libc::S_IFREG
                            && identity_from_stat(&dest_stat) == Some(expected)
                        {
                            None
                        } else {
                            Some(retirement.lock().map_err(|_| {
                                std::io::Error::other("retirement authority lock poisoned")
                            })?)
                        }
                    } else {
                        Some(retirement.lock().map_err(|_| {
                            std::io::Error::other("retirement authority lock poisoned")
                        })?)
                    }
                } else {
                    Some(
                        retirement.lock().map_err(|_| {
                            std::io::Error::other("retirement authority lock poisoned")
                        })?,
                    )
                }
            } else {
                Some(
                    retirement
                        .lock()
                        .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?,
                )
            };
        let _permits = self.publish_blocking(
            session_admission.as_deref(),
            run_admission.as_deref(),
            admission,
            lineage.as_deref_mut(),
            validate_source,
        )?;
        self.finish_commit_blocking(lineage.as_deref_mut())
    }

    #[cfg(unix)]
    fn publish_blocking<'a>(
        &mut self,
        session_admission: Option<&'a PublicationAdmission>,
        run_admission: Option<&'a PublicationAdmission>,
        transaction_admission: Option<&'a PublicationAdmission>,
        mut lineage: Option<&mut RetirementLineage>,
        validate_source: impl Fn() -> Result<()>,
    ) -> Result<[Option<PublicationPermit<'a>>; 3]> {
        let ordinary_create = self.rooted.verify_destination_address
            && self.independent_publication
            && lineage.is_none()
            && self.rooted.local_source_effects.is_none()
            && self.group_links.is_none()
            && !self.backup_address;
        let ordinary_single_link_update = self.rooted.verify_destination_address
            && lineage.is_none()
            && self.rooted.local_source_effects.is_none()
            && self.group_links.is_none()
            && !self.backup_address
            && !self.strict_cleanup
            && matches!(
                self.expected_destination,
                HeldDestinationExpectation::Unchanged(_)
            );
        let (permits, is_type_transition) = if ordinary_create {
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::BeforeDestinationObservation);
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::AfterDestinationObservation);
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::BeforeAdmission);
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::BeforeAdmission);
            validate_source()?;
            let permits =
                admit_publication(session_admission, run_admission, transaction_admission)?;
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::AfterAdmission);
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::AfterAdmission);
            validate_source()?;
            self.verify_parent_binding()?;
            if self.reuse_staging_directory || self.shared_staging_directory {
                self.verify_private_directory_name_blocking()?;
            }
            self.observe_staging()?;
            // The no-replace link/rename below is the absence check, including
            // for arrivals after admission. There is no OLD or group to observe.
            (permits, false)
        } else if ordinary_single_link_update {
            let HeldDestinationExpectation::Unchanged(expected) = self.expected_destination else {
                unreachable!("matched Unchanged above");
            };
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::BeforeDestinationObservation);
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::AfterDestinationObservation);
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::BeforeAdmission);
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::BeforeAdmission);
            validate_source()?;
            let permits =
                admit_publication(session_admission, run_admission, transaction_admission)?;
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::AfterAdmission);
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::AfterAdmission);
            validate_source()?;
            self.verify_parent_binding()?;
            let named = stat_at_optional(self.parent_fd.as_raw_fd(), &self.destination_name)?
                .ok_or_else(|| RootedFsError::DestinationChanged(self.destination_path.clone()))?;
            if named.st_mode & libc::S_IFMT != libc::S_IFREG
                || named.st_nlink != 1
                || identity_from_stat(&named) != Some(expected)
            {
                return Err(RootedFsError::DestinationChanged(
                    self.destination_path.clone(),
                ));
            }
            if self.reuse_staging_directory || self.shared_staging_directory {
                self.verify_private_directory_name_blocking()?;
            }
            self.observe_staging()?;
            (permits, false)
        } else {
            self.verify_parent_binding()?;
            self.verify_expected_destination_with_lineage(lineage.as_deref_mut())?;
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::BeforeDestinationObservation);

            let dest_stat = stat_at_optional(self.parent_fd.as_raw_fd(), &self.destination_name)?;
            let staged_stat = stat_at_optional(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?;
            // Original absence authorizes no-replace publication only. A transient
            // foreign kind must not upgrade it to exchange after an absence ABA.
            let is_type_transition = !matches!(
                self.expected_destination,
                HeldDestinationExpectation::Absent
            ) && match (dest_stat, staged_stat) {
                (Some(dest), Some(staged)) => {
                    let dest_is_dir = (dest.st_mode & libc::S_IFMT) == libc::S_IFDIR;
                    let staged_is_dir = (staged.st_mode & libc::S_IFMT) == libc::S_IFDIR;
                    dest_is_dir != staged_is_dir
                }
                _ => false,
            };

            if dest_stat.is_some_and(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFDIR) {
                let directory = open_dir_at(self.parent_fd.as_raw_fd(), &self.destination_name)?;
                if !scan::directory_is_empty(directory.as_raw_fd())
                    .map_err(|error| std::io::Error::other(error.to_string()))?
                {
                    return Err(RootedFsError::NonEmptyDirectoryReplacement(
                        self.destination_path.clone(),
                    ));
                }
            }
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::AfterDestinationObservation);
            // These checks detect observed races, not an atomic compare-and-swap.
            // A child arriving after the empty check must never be recursively removed.
            self.verify_parent_binding()?;
            self.verify_expected_destination_with_lineage(lineage.as_deref_mut())?;

            // Admission is the beginning of native publication, after potentially
            // blocking validation. A later close cannot interrupt or roll it back.
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::BeforeAdmission);
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::BeforeAdmission);
            self.verify_parent_binding()?;
            self.verify_expected_destination_with_lineage(lineage.as_deref_mut())?;
            let staging_check = self.observe_staging();
            // Capture OLD after preparation waits, before late admission; retain it
            // only for native publication/cleanup. This is still not portable CAS.
            self.retired_destination = match lineage.as_deref_mut() {
                Some(lineage) => OldDestinationObservation::capture(
                    self.parent_fd.as_raw_fd(),
                    &self.destination_name,
                    &self.destination_path,
                    self.expected_destination,
                    lineage,
                    if is_type_transition {
                        RetirementStep::Exchange
                    } else {
                        RetirementStep::Unlink
                    },
                    self.rooted.local_source_effects.as_ref(),
                )?,
                None => {
                    // Preserve capture's last native absence check. There can be
                    // no OLD observation or retirement effect on this path.
                    self.verify_expected_destination_with_lineage(None)?;
                    None
                }
            };
            // Check the hardlink's exact post-preparation source last, after all
            // blocking namespace/lineage checks, never by adopting a fresh identity.
            validate_source()?;
            staging_check?;
            self.validate_publication_source_effect_blocking()?;
            let permits =
                admit_publication(session_admission, run_admission, transaction_admission)?;
            #[cfg(test)]
            self.rooted
                .pause_mutation(PublicationPausePoint::AfterAdmission);
            #[cfg(test)]
            self.pause_publication(PublicationPausePoint::AfterAdmission);
            self.verify_parent_binding()?;
            self.verify_expected_destination_with_lineage(lineage.as_deref_mut())?;
            if let Some(old) = &self.retired_destination {
                let named = stat_at_optional(self.parent_fd.as_raw_fd(), &self.destination_name)?
                    .ok_or_else(|| {
                    RootedFsError::DestinationChanged(self.destination_path.clone())
                })?;
                old.verify(&named, &self.destination_path)?;
            }
            let staging_check = self.observe_staging();
            validate_source()?;
            staging_check?;
            self.validate_publication_source_effect_blocking()?;
            // Repeat selected SOURCE/data validation after effect admission. Check
            // the group creator and this destination name after the callback.
            if self.rooted.local_source_effects.is_some() {
                validate_source()?;
            }
            self.verify_group_creator_blocking()?;
            // SOURCE census can block after the preceding OLD observations. Never
            // retire an inode that acquired a foreign alias during that validation.
            self.verify_parent_binding()?;
            self.verify_expected_destination_with_lineage(lineage.as_deref_mut())?;
            if let Some(old) = &self.retired_destination {
                let named = stat_at_optional(self.parent_fd.as_raw_fd(), &self.destination_name)?
                    .ok_or_else(|| {
                    RootedFsError::DestinationChanged(self.destination_path.clone())
                })?;
                old.verify(&named, &self.destination_path)?;
            }
            if self.rooted.local_source_effects.is_some()
                || self.reuse_staging_directory
                || self.shared_staging_directory
            {
                // Directory renames preserve the staged FILE seal and link count.
                self.verify_private_cleanup_directory_blocking()?;
            }
            self.observe_staging()?;
            (permits, is_type_transition)
        };
        let mut published_via_link = false;
        if is_type_transition {
            rename_exchange_at(
                self.staging_dir_fd.as_raw_fd(),
                &self.temp_name,
                self.parent_fd.as_raw_fd(),
                &self.destination_name,
            )?;
            self.disposition = NamespaceDisposition::Published;
        } else if matches!(
            self.expected_destination,
            HeldDestinationExpectation::Absent
        ) {
            let renamed = if self.group_links.is_none() && !self.strict_cleanup {
                rename_noreplace_at(
                    self.staging_dir_fd.as_raw_fd(),
                    &self.temp_name,
                    self.parent_fd.as_raw_fd(),
                    &self.destination_name,
                )
                .map_err(|error| match error {
                    RootedFsError::Io(ref io) if io.raw_os_error() == Some(libc::EEXIST) => {
                        RootedFsError::DestinationChanged(self.destination_path.clone())
                    }
                    other => other,
                })?
            } else {
                false
            };
            if !renamed {
                // linkat does not replace a name that appeared after validation, and
                // does not follow the staged symlink. Staging is on this filesystem.
                link_at(
                    self.staging_dir_fd.as_raw_fd(),
                    &self.temp_name,
                    self.parent_fd.as_raw_fd(),
                    &self.destination_name,
                )
                .map_err(|error| match error {
                    RootedFsError::Io(ref io) if io.raw_os_error() == Some(libc::EEXIST) => {
                        RootedFsError::DestinationChanged(self.destination_path.clone())
                    }
                    other => other,
                })?;
                published_via_link = true;
            }
            self.disposition = NamespaceDisposition::Published;
        } else {
            rename_between_at(
                self.staging_dir_fd.as_raw_fd(),
                &self.temp_name,
                self.parent_fd.as_raw_fd(),
                &self.destination_name,
            )?;
            self.disposition = NamespaceDisposition::Published;
        }

        #[cfg(test)]
        self.rooted
            .pause_mutation(PublicationPausePoint::AfterPublication);
        if let Some(links) = &self.group_links {
            links
                .lock()
                .map_err(|_| RootedFsError::IncompleteStagedGroup)?
                .record_publication(&self.destination_path)
                .map_err(|error| RootedFsError::CommittedFinalizationFailed {
                    path: self.destination_path.clone(),
                    reason: error.to_string(),
                })?;
            if !matches!(
                self.expected_destination,
                HeldDestinationExpectation::Absent
            ) {
                self.group_private_link = None;
            }
        }
        self.cleanup_owned = if is_type_transition {
            self.retired_destination
                .as_ref()
                .and_then(|old| old.cleanup_identity())
        } else if published_via_link {
            self.cleanup_owned
        } else {
            None
        };
        self.advance_staging(if published_via_link { 1 } else { 0 })
            .map_err(|error| RootedFsError::CommittedFinalizationFailed {
                path: self.destination_path.clone(),
                reason: error.to_string(),
            })?;
        if let Some(observation) = self.retired_destination.as_mut() {
            observation
                .record(
                    lineage.ok_or_else(|| {
                        std::io::Error::other("missing original retirement authority")
                    })?,
                    if is_type_transition {
                        RetirementStep::Exchange
                    } else {
                        RetirementStep::Unlink
                    },
                    &self.destination_path,
                )
                .map_err(|error| RootedFsError::CommittedFinalizationFailed {
                    path: self.destination_path.clone(),
                    reason: error.to_string(),
                })?;
        }
        if !is_type_transition {
            // Never retain old inode descriptors across file work or tree lifetime.
            self.retired_destination = None;
        }
        Ok(permits)
    }

    #[cfg(unix)]
    fn validate_publication_source_effect_blocking(&self) -> Result<()> {
        self.rooted.require_source_effect_blocking(SourceEffect {
            kind: SourceEffectKind::LeafPublication,
            parent: self.parent_fd.as_raw_fd(),
            name: &self.destination_name,
            object: None,
            path: &self.destination_path,
        })
    }

    #[cfg(unix)]
    fn finish_commit_blocking(
        &mut self,
        mut lineage: Option<&mut RetirementLineage>,
    ) -> Result<()> {
        let mut staged_link_removed = false;
        let mut cleanup = || -> Result<()> {
            let removed = self.remove_owned_contents()?;
            if removed {
                staged_link_removed = matches!(
                    self.expected_destination,
                    HeldDestinationExpectation::Absent
                );
                if let Some(observation) = self.retired_destination.as_mut() {
                    observation.record(
                        lineage.as_deref_mut().ok_or_else(|| {
                            std::io::Error::other("missing original retirement authority")
                        })?,
                        RetirementStep::Unlink,
                        &self.destination_path,
                    )?;
                }
            } else if self.retired_destination.is_some() {
                // A missing OLD binding is not proof of completed retirement:
                // a foreign rename may have retained the original inode elsewhere.
                return Err(RootedFsError::DestinationChanged(
                    self.destination_path.clone(),
                ));
            }
            self.retired_destination = None;
            if self.shared_staging_directory {
                Ok(())
            } else {
                self.release_private_directory_blocking()
            }
        };
        let cleanup_result = cleanup();
        if staged_link_removed {
            self.advance_staging(-1).map_err(|error| {
                RootedFsError::CommittedFinalizationFailed {
                    path: self.destination_path.clone(),
                    reason: error.to_string(),
                }
            })?;
        }
        cleanup_result.map_err(|error| RootedFsError::CommittedCleanupPending {
            path: self.destination_path.clone(),
            reason: format!(
                "{error}; private staging entry: {}",
                self.destination_path
                    .with_file_name(&self.staging_dir_name)
                    .display(),
            ),
        })?;
        self.verify_parent_binding()
            .map_err(|error| RootedFsError::CommittedParentChanged {
                path: self.destination_path.clone(),
                reason: error.to_string(),
            })
    }

    #[cfg(not(unix))]
    fn commit_blocking(
        &mut self,
        _admission: Option<&PublicationAdmission>,
        _validate_source: impl Fn() -> Result<()>,
    ) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    fn verify_parent_binding(&self) -> Result<()> {
        if self.backup_address {
            self.rooted
                .verify_backup_address_blocking(&self.destination_path)?;
        }
        if self.destination_path.file_name() != Some(&self.destination_name) {
            return Err(RootedFsError::DestinationChanged(
                self.destination_path.clone(),
            ));
        }
        self.rooted
            .verify_parent_binding_blocking(&self.destination_path, &self.parent_fd)
            .map_err(|_| RootedFsError::DestinationChanged(self.destination_path.clone()))
    }

    #[cfg(unix)]
    fn verify_expected_destination(&self) -> Result<()> {
        if matches!(
            self.expected_destination,
            HeldDestinationExpectation::Absent
        ) {
            return self.verify_expected_destination_with_lineage(None);
        }
        let mut lineage = self
            .rooted
            .retirement
            .lock()
            .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
        self.verify_expected_destination_with_lineage(Some(&mut lineage))
    }

    #[cfg(unix)]
    fn verify_expected_destination_with_lineage(
        &self,
        lineage: Option<&mut RetirementLineage>,
    ) -> Result<()> {
        match self.expected_destination {
            HeldDestinationExpectation::Absent => verify_absent_at(
                self.parent_fd.as_raw_fd(),
                &self.destination_name,
                &self.destination_path,
            ),
            expected => {
                let lineage = lineage.ok_or_else(|| {
                    std::io::Error::other("missing original retirement authority")
                })?;
                let HeldDestinationExpectation::Unchanged(expected) = expected else {
                    return Ok(());
                };
                let actual = stat_at_optional(self.parent_fd.as_raw_fd(), &self.destination_name)?
                    .and_then(|stat| identity_from_stat(&stat));
                if actual == Some(lineage.resolve(expected)?) {
                    Ok(())
                } else {
                    Err(RootedFsError::DestinationChanged(
                        self.destination_path.clone(),
                    ))
                }
            }
        }
    }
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

impl Drop for RootedNamespaceTransaction {
    fn drop(&mut self) {
        if self.disposition != NamespaceDisposition::Owned {
            return;
        }
        #[cfg(unix)]
        {
            // Drop cannot report failure; explicit abort reports retained artifacts.
            let _ = self.abort_blocking();
        }
    }
}

#[cfg(all(unix, feature = "acl"))]
fn check_acl_text_bounded(text: String) -> Result<Option<String>> {
    if text.len() > crate::protocol::MAX_ACL_TEXT_BYTES {
        return Err(RootedFsError::AclSetTooLarge {
            len: text.len(),
            max: crate::protocol::MAX_ACL_TEXT_BYTES,
        });
    }
    Ok(Some(text))
}

impl RootedFs {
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
            RootedMutationAdmission::Unrestricted => false,
        }
    }

    /// Session/endpoint destination owners must require preflight before cloning
    /// handlers. An unstarted owner then cannot mutate by omitting NamespaceBegin.
    pub fn require_namespace_qualification(&mut self) {
        self.namespace_qualification_required = true;
    }

    fn require_writable(&self) -> Result<()> {
        if matches!(self.mutation_admission, RootedMutationAdmission::ReadOnly) {
            return Err(RootedFsError::ReadOnlyRoot);
        }
        #[cfg(unix)]
        self.require_namespace_sealed()?;
        Ok(())
    }

    #[cfg(unix)]
    fn admit_mutation_blocking(
        &self,
        effect: SourceEffect<'_>,
    ) -> Result<[Option<PublicationPermit<'_>>; 3]> {
        self.admit_mutation_with_transaction_blocking(None, effect)
    }

    #[cfg(unix)]
    fn admit_mutation_with_transaction_blocking<'a>(
        &'a self,
        transaction: Option<&'a PublicationAdmission>,
        effect: SourceEffect<'_>,
    ) -> Result<[Option<PublicationPermit<'a>>; 3]> {
        self.require_writable()?;
        self.require_source_effect_blocking(effect)?;
        self.admit_validated_observation_blocking(transaction)
    }

    // Observation admission retains cancellation/session ordering but grants no
    // setter or namespace authority. Callers must remain read-only afterward.
    #[cfg(unix)]
    fn admit_validated_observation_blocking<'a>(
        &'a self,
        transaction: Option<&'a PublicationAdmission>,
    ) -> Result<[Option<PublicationPermit<'a>>; 3]> {
        if matches!(self.mutation_admission, RootedMutationAdmission::ReadOnly) {
            return Err(RootedFsError::ReadOnlyRoot);
        }
        self.require_namespace_sealed()?;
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
        let source = source_observations::operator::acquire(root, true, true)?;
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
    pub(crate) fn source_run_cancellation(
        &self,
        _source_race: bool,
    ) -> Result<Arc<std::sync::atomic::AtomicBool>> {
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
            Arc::ptr_eq(&self.source_observations, &other.source_observations)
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
    pub(crate) fn validate_catalogued_source_blocking(&self, _path: &RelativePath) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn validate_source_observation_blocking(&self, _path: &RelativePath) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn changed_source_read(&self, _path: &RelativePath) -> RootedFsError {
        RootedFsError::UnsupportedPlatform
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
    pub(crate) fn validate_source_reader_reference_blocking(
        &self,
        _reference: crate::engine::domain::SourceReference,
        _file: &std::fs::File,
    ) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(not(unix))]
    pub(crate) fn source_reference_blocking(
        &self,
        _path: &RelativePath,
    ) -> Result<crate::engine::domain::SourceReference> {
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
        if self.source_path_continuity {
            self.verify_root_path_blocking()?;
        }
        Ok(())
    }

    pub(crate) fn uses_direct_source_address(&self) -> bool {
        self.direct_source_address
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
    pub(crate) fn selected_entry_stream(
        &self,
        _path: RelativePath,
        request: crate::engine::scan::ScanRequest,
    ) -> crate::engine::reconcile::EntryStream {
        self.entry_stream(request)
    }

    #[cfg(not(unix))]
    pub(crate) fn source_entry_stream(
        &self,
        request: crate::engine::scan::ScanRequest,
    ) -> crate::engine::reconcile::EntryStream {
        self.entry_stream(request)
    }

    #[cfg(not(unix))]
    pub(crate) fn selected_source_entry_stream(
        &self,
        path: RelativePath,
        request: crate::engine::scan::ScanRequest,
    ) -> crate::engine::reconcile::EntryStream {
        self.selected_entry_stream(path, request)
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
            let reference = self.source_reference_blocking(relative)?;
            self.validate_source_reader_reference_blocking(reference, file)?;
            let metadata = file.metadata()?;
            if !metadata.is_file()
                || crate::endpoint::source_identity::metadata_identity(&metadata, EntryKind::File)
                    != Some(scanned)
            {
                return Err(self.changed_source_read(relative));
            }
            #[cfg(test)]
            self.pause_file_observation();
            self.validate_source_reader_reference_blocking(reference, file)?;
            return Ok(metadata);
        }
        let mut lineage = self
            .retirement
            .lock()
            .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
        self.validate_source_observation_blocking(relative)?;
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
        self.validate_source_observation_blocking(relative)?;
        let (parent, leaf) = self.open_parent_blocking(relative.as_path())?;
        let stat = stat_at_no_follow(parent.as_raw_fd(), &leaf)?;
        self.validate_source_observation_blocking(relative)?;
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
                    return Self::create_regular_stage(transaction);
                }
                // Only a qualified absence or the legacy unsealed case may
                // reach creation. A lost observed parent errors above.
            }
            self.create_directories_blocking(&parent)?;
        }
        self.begin_staged_file_with_expectation_blocking(relative, expected)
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
        if self.source_path_continuity && !self.direct_source_address {
            self.validate_operator_address_blocking()
        } else {
            verify_root_path_identity(&self.root_path, self.root_fd.as_raw_fd())
        }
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
    /// A selected FILE link retires its LINK name, never the captured referent.
    #[cfg(unix)]
    pub(crate) fn remove_source_file_member_blocking(
        &self,
        relative: &RelativePath,
        expected: &HardlinkSourceState,
    ) -> Result<HardlinkSourceState> {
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
            let _permit = self.admit_mutation_blocking(SourceEffect {
                kind: SourceEffectKind::NamespaceRetirement,
                parent: parent.as_raw_fd(),
                name: &leaf,
                object: Some(link.as_raw_fd()),
                path: relative.as_path(),
            })?;
            self.verify_source_root_path_blocking()?;
            self.validate_source_input_file_blocking(relative, &target)?;
            if identity_from_stat(&stat_at_no_follow(parent.as_raw_fd(), &leaf)?)
                != Some(link_version)
                || hardlink_state_from_stat(&stat_fd(target.as_raw_fd())?, relative.as_path())?
                    != *expected
            {
                return Err(self.changed_source_read(relative));
            }
            unlink_at(parent.as_raw_fd(), &leaf, false)?;
            let after =
                hardlink_state_from_stat(&stat_fd(target.as_raw_fd())?, relative.as_path())?;
            if after != *expected {
                return Err(RootedFsError::DestinationChanged(
                    relative.as_path().to_path_buf(),
                ));
            }
            return Ok(after);
        }
        let (member, before) = self.open_source_member_blocking(relative.as_path(), expected)?;
        self.verify_parent_binding_blocking(relative.as_path(), &member.parent)?;
        let _permit = self.admit_mutation_blocking(SourceEffect {
            kind: SourceEffectKind::NamespaceRetirement,
            parent: member.parent.as_raw_fd(),
            name: &member.leaf,
            object: Some(member.file.as_raw_fd()),
            path: relative.as_path(),
        })?;
        self.verify_source_root_path_blocking()?;
        self.validate_source_input_file_blocking(relative, &member.file)?;
        if hardlink_state_from_stat(&stat_fd(member.file.as_raw_fd())?, relative.as_path())?
            != *expected
        {
            return Err(self.changed_source_read(relative));
        }
        unlink_at(member.parent.as_raw_fd(), &member.leaf, false)?;
        let after =
            hardlink_state_from_stat(&stat_fd(member.file.as_raw_fd())?, relative.as_path())?;
        if !after_own_unlink(before, after) {
            return Err(RootedFsError::DestinationChanged(
                relative.as_path().to_path_buf(),
            ));
        }
        Ok(after)
    }

    #[cfg(not(unix))]
    pub(crate) fn remove_source_file_member_blocking(
        &self,
        _relative: &RelativePath,
        _expected: &HardlinkSourceState,
    ) -> Result<HardlinkSourceState> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Create one directory beneath the pinned root without following any
    /// peer-controlled parent symlink. The name must remain absent; existing
    /// entries are refused rather than adopted as our creation. The returned
    /// identity belongs to the held no-follow descriptor opened at creation.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn create_directory_blocking(&self, relative: &RelativePath) -> Result<EntryIdentity> {
        self.create_directory_path_blocking(relative.as_path())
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
            self.remove_path_blocking(
                relative.as_path(),
                false,
                RemovalAuthority::Source(expected_identity),
            )
            .map(|_| ())
        }
        #[cfg(not(unix))]
        {
            let _ = (relative, expected_identity);
            Err(RootedFsError::UnsupportedPlatform)
        }
    }

    /// Read bounded metadata from the scanned observation on a blocking worker,
    /// never minting source authority from a fresh pathname lookup.
    pub(crate) fn read_observed_xattrs_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
    ) -> Result<Vec<(OsString, Vec<u8>)>> {
        self.read_observed_metadata_blocking(relative, kind, expected, read_xattrs_from_file)
    }

    pub(crate) fn read_observed_acl_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
    ) -> Result<Option<String>> {
        self.read_observed_metadata_blocking(relative, kind, expected, |file| {
            self.read_acl_from_file(file)
        })
    }

    #[cfg(unix)]
    fn read_observed_metadata_blocking<T>(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
        read: impl FnOnce(&File) -> Result<T>,
    ) -> Result<T> {
        if self.is_source_authority() {
            if self.uses_direct_source_address() {
                self.verify_source_root_path_blocking()?;
                if kind == EntryKind::File {
                    let file = self.open_source_input_blocking(relative)?;
                    let window = self.begin_source_input_read_blocking(relative, &file)?;
                    if crate::endpoint::source_identity::metadata_identity(&file.metadata()?, kind)
                        != Some(expected)
                    {
                        return Err(self.changed_source_read(relative));
                    }
                    let value = read(window.file())?;
                    window.finish()?;
                    return Ok(value);
                }
                let file = self.open_xattr_entry_blocking(relative.as_path(), kind)?;
                if crate::endpoint::source_identity::metadata_identity(&file.metadata()?, kind)
                    != Some(expected)
                {
                    return Err(self.changed_source_read(relative));
                }
                let value = read(&file)?;
                if crate::endpoint::source_identity::metadata_identity(&file.metadata()?, kind)
                    != Some(expected)
                    || self.path_identity_blocking(relative)? != Some((kind, expected))
                {
                    return Err(self.changed_source_read(relative));
                }
                self.verify_source_root_path_blocking()?;
                return Ok(value);
            }
            let file = if kind == EntryKind::File {
                self.open_observed_regular_blocking(relative)?
            } else {
                self.open_xattr_entry_blocking(relative.as_path(), kind)?
            };
            let window = self.begin_source_read_blocking(relative, &file)?;
            if crate::endpoint::source_identity::metadata_identity(&file.metadata()?, kind)
                != Some(expected)
            {
                return Err(self.changed_source_read(relative));
            }
            let value = read(window.file())?;
            window.finish()?;
            return Ok(value);
        }
        self.read_observed_destination_metadata_blocking(relative, kind, expected, read)
            .map_err(|error| match error {
                RootedFsError::DestinationChanged(path) => {
                    RootedFsError::SourceMetadataChanged(path)
                }
                error => error,
            })
    }

    /// Retained OLD metadata has destination identity and lineage, never a
    /// SOURCE read window or a source-change/retry classification.
    #[cfg(unix)]
    fn read_observed_destination_metadata_blocking<T>(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
        read: impl FnOnce(&File) -> Result<T>,
    ) -> Result<T> {
        let mut lineage = self
            .retirement
            .lock()
            .map_err(|_| std::io::Error::other("retirement authority lock poisoned"))?;
        self.verify_root_path_blocking()?;
        let expected = lineage.resolve(expected)?;
        let file = self.open_xattr_entry_blocking(relative.as_path(), kind)?;
        let changed = || RootedFsError::DestinationChanged(relative.as_path().to_path_buf());
        let validate = || -> Result<()> {
            if crate::endpoint::local_identity::metadata_identity(&file.metadata()?, kind)
                != Some(expected)
            {
                return Err(changed());
            }
            Ok(())
        };
        validate()?;
        let value = read(&file)?;
        validate()?;
        // Resolve only to compare with the required observation, not to grant
        // a new identity. The value came from the same held FD at both checks.
        if self.path_identity_blocking(relative)? != Some((kind, expected)) {
            return Err(changed());
        }
        Ok(value)
    }

    #[cfg(not(unix))]
    fn read_observed_metadata_blocking<T>(
        &self,
        _relative: &RelativePath,
        _kind: EntryKind,
        _expected: EntryIdentity,
        _read: impl FnOnce(&File) -> Result<T>,
    ) -> Result<T> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Read preservation xattrs through a regular file handle opened beneath
    /// this root. The caller must pass the handle whose identity was validated
    /// for the in-flight transfer; this keeps metadata bound to those bytes.
    pub fn read_open_file_xattrs_blocking(
        &self,
        file: &File,
        relative: &RelativePath,
    ) -> Result<Vec<(OsString, Vec<u8>)>> {
        if !file.metadata()?.file_type().is_file() {
            return Err(RootedFsError::NotRegularFile(
                relative.as_path().to_path_buf(),
            ));
        }
        if let Some(read) = self.begin_original_source_read_blocking(relative, file)? {
            let value = read.xattrs()?;
            read.finish()?;
            return Ok(value);
        }
        read_xattrs_from_file(file)
    }

    /// Mirror an extended-attribute set onto a regular file beneath the
    /// pinned root: every requested attribute is set and every existing
    /// attribute absent from the request is removed. The leaf is opened without
    /// following a symlink and every mutation goes through that held
    /// descriptor. Directories require observed journal finalization;
    /// symlinks are refused.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn write_xattrs_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        xattrs: &[(OsString, Vec<u8>)],
    ) -> Result<()> {
        if kind == EntryKind::Directory {
            return Err(RootedFsError::UnobservedDirectoryMutation);
        }
        self.write_preservation_blocking(
            relative,
            kind,
            &MetadataPreservation {
                xattrs: Some(xattrs),
                ..Default::default()
            },
        )
    }

    /// Read a file's ACL through the already-open handle for its in-flight
    /// transfer, rather than reopening the visible path for a metadata RPC.
    pub fn read_open_file_acl_blocking(
        &self,
        file: &File,
        relative: &RelativePath,
    ) -> Result<Option<String>> {
        if !file.metadata()?.file_type().is_file() {
            return Err(RootedFsError::NotRegularFile(
                relative.as_path().to_path_buf(),
            ));
        }
        if let Some(read) = self.begin_original_source_read_blocking(relative, file)? {
            let value = read.acl()?;
            read.finish()?;
            return Ok(value);
        }
        self.read_acl_from_file(file)
    }

    /// Mirror an access-control list, as exacl unified-entries text, onto one
    /// regular file beneath the pinned root. An empty string clears the
    /// list (on Linux the mode-derived base entries are restored, matching
    /// `LocalEndpoint::write_acl`). The leaf is opened without following a
    /// symlink and every mutation goes through that held descriptor.
    /// Directories require observed journal finalization; symlinks are refused.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn write_acl_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        acl: &str,
    ) -> Result<()> {
        if kind == EntryKind::Directory {
            return Err(RootedFsError::UnobservedDirectoryMutation);
        }
        if kind == EntryKind::Symlink {
            return Err(RootedFsError::UnsupportedSymlinkAcls);
        }
        self.write_preservation_blocking(
            relative,
            kind,
            &MetadataPreservation {
                acl: Some(acl),
                ..Default::default()
            },
        )
    }

    /// Demand-driven flags bound to the scanned inode, not an unchecked pathname.
    #[cfg(target_os = "macos")]
    pub(crate) fn read_observed_bsd_flags_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
    ) -> Result<u32> {
        use std::os::macos::fs::MetadataExt;
        self.read_observed_metadata_blocking(relative, kind, expected, |file| {
            Ok(file.metadata()?.st_flags())
        })
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn read_observed_bsd_flags_blocking(
        &self,
        _relative: &RelativePath,
        _kind: EntryKind,
        _expected: EntryIdentity,
    ) -> Result<u32> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Read demand-driven flags from the ORIGINAL held content descriptor.
    /// The source carrier owns identity/name validation around this read.
    #[cfg(target_os = "macos")]
    pub(crate) fn read_open_file_bsd_flags_blocking(&self, file: &File) -> Result<u32> {
        use std::os::macos::fs::MetadataExt;
        Ok(file.metadata()?.st_flags())
    }

    #[cfg(not(target_os = "macos"))]
    pub(crate) fn read_open_file_bsd_flags_blocking(&self, _file: &File) -> Result<u32> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Mirror BSD file flags onto one regular file beneath the pinned
    /// root (macOS only): 0 clears every flag. The leaf is opened without
    /// following a symlink and the mutation goes through that held
    /// descriptor. Directories require observed journal finalization;
    /// symlinks are refused.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn write_bsd_flags_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        flags: u32,
    ) -> Result<()> {
        if kind == EntryKind::Directory {
            return Err(RootedFsError::UnobservedDirectoryMutation);
        }
        if kind == EntryKind::Symlink {
            return Err(RootedFsError::UnsupportedSymlinkBsdFlags);
        }
        self.write_preservation_blocking(
            relative,
            kind,
            &MetadataPreservation {
                bsd_flags: Some(flags),
                ..Default::default()
            },
        )
    }

    /// Apply requested metadata to an existing entry beneath the pinned root.
    /// Regular files and directories are identity-checked through the same held
    /// no-follow descriptor used for mutation. Later namespace substitution
    /// cannot redirect chmod/timestamps to a different inode. This is an
    /// in-place update, not an atomic multi-field transaction.
    ///
    /// Symlink timestamps use a held parent and AT_SYMLINK_NOFOLLOW. Their
    /// identity check and timestamp syscall are separate: they detect observed
    /// substitution but do not provide compare-and-swap on the symlink inode.
    ///
    /// This is a blocking syscall API and must run on a blocking worker.
    pub fn apply_metadata_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        expected: EntryIdentity,
        unix_mode: Option<u32>,
        modified: Option<Timestamp>,
    ) -> Result<()> {
        self.apply_observed_preservation_blocking(
            relative,
            kind,
            expected,
            unix_mode,
            modified,
            &MetadataPreservation::default(),
        )
        .map(|_| ())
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
            local_source_effects: None,
            verify_destination_address: false,
            staging_pool: None,
            source_path_continuity: false,
            direct_source_address: false,
            source_observations: Arc::new(std::sync::Mutex::new(Default::default())),
            source_activity: Arc::new(source_activity::Activity::default()),
            destination_namespace: None,
            namespace_qualification_required: false,
            namespace_prefix: PathBuf::new(),
            #[cfg(test)]
            mutation_pause: Arc::new(std::sync::Mutex::new(None)),
            #[cfg(all(test, unix))]
            file_observation_pause: Arc::new(std::sync::Mutex::new(None)),
            root_path: Arc::new(root),
            root_fd: Arc::new(root_fd),
            retirement: Arc::new(std::sync::Mutex::new(RetirementLineage::default())),
        }
    }

    #[cfg(not(unix))]
    fn open_blocking(_root: PathBuf) -> Result<Self> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    #[cfg(unix)]
    fn open_regular_path_blocking(&self, relative: &Path) -> Result<File> {
        self.validate_source_binding_blocking(relative, true)?;
        let (parent, leaf) = self.open_parent_blocking(relative)?;
        let file = open_file_at(parent.as_raw_fd(), &leaf)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(RootedFsError::NotRegularFile(relative.to_path_buf()));
        }
        let path = RelativePath::new(relative.to_path_buf())
            .map_err(|_| RootedFsError::InvalidRelativePath)?;
        if self.is_source_authority() {
            let reference = self.source_reference_blocking(&path)?;
            self.validate_source_reader_reference_blocking(reference, &file)?;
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
        let private_creation = self.admit_private_creation_blocking(SourceEffect {
            kind: if matches!(origin, StagingOrigin::Created) {
                SourceEffectKind::LeafPublication
            } else {
                SourceEffectKind::Unknown
            },
            parent: parent_fd.as_raw_fd(),
            name: &destination_name,
            object: None,
            path: relative,
        })?;
        let reusable = matches!(expected, ExpectedDestination::Absent)
            && matches!(origin, StagingOrigin::Created);
        let pool = self.staging_pool.as_ref().filter(|_| reusable);
        let allow_shared = matches!(origin, StagingOrigin::Created);
        let checked = self.checkout_staging_directory(relative, &parent_fd, pool, allow_shared)?;
        Ok(RootedNamespaceTransaction {
            #[cfg(test)]
            publication_pause: None,
            rooted: self.clone(),
            expected_destination,
            independent_publication: matches!(expected, ExpectedDestination::Absent)
                && matches!(origin, StagingOrigin::Created),
            parent_fd,
            staging_parent_fd: checked.staging_parent_fd,
            staging_dir_fd: checked.staging_dir_fd,
            staging_dir_name: checked.staging_dir_name,
            reuse_staging_directory: checked.reuse_staging_directory,
            shared_staging_directory: checked.shared_staging_directory,
            parent_is_setgid: checked.parent_is_setgid,
            private_creation,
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
                let _permit = self.admit_mutation_blocking(SourceEffect {
                    kind: SourceEffectKind::LinkCountChange,
                    parent: source_parent.as_raw_fd(),
                    name: &source_leaf,
                    object: Some(source_file.as_raw_fd()),
                    path: source,
                })?;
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
            .map(|gate| gate.lock())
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
                    let _permit = self.admit_mutation_blocking(SourceEffect {
                        kind: SourceEffectKind::DirectoryNamespaceChange,
                        parent: current_fd.as_raw_fd(),
                        name,
                        object: None,
                        path: &prefix,
                    })?;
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
    fn create_directory_path_blocking(&self, relative: &Path) -> Result<EntryIdentity> {
        let gate = self.namespace_creation_gate()?;
        let _creation = gate
            .as_ref()
            .map(|gate| gate.lock())
            .transpose()
            .map_err(|_| RootedFsError::NamespaceCatalogueTerminal)?;
        let (parent, leaf) = self.open_parent_blocking(relative)?;
        let leaf_c = component_cstring(&leaf)?;
        self.require_writable()?;
        self.namespace_predicts_absent(relative, parent.as_raw_fd())?;
        self.verify_parent_binding_blocking(relative, &parent)?;
        let _permit = self.admit_mutation_blocking(SourceEffect {
            kind: SourceEffectKind::DirectoryNamespaceChange,
            parent: parent.as_raw_fd(),
            name: &leaf,
            object: None,
            path: relative,
        })?;
        self.verify_parent_binding_blocking(relative, &parent)?;
        let result = unsafe {
            // SAFETY: `parent` remains open and `leaf_c` is a live single
            // component. mkdirat creates only beneath the already-resolved
            // parent; the process umask applies to the requested default mode.
            libc::mkdirat(parent.as_raw_fd(), leaf_c.as_ptr(), 0o777)
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let created = stat_at_optional(parent.as_raw_fd(), &leaf)?
            .and_then(|stat| identity_from_stat(&stat))
            .ok_or_else(|| RootedFsError::DestinationChanged(relative.to_path_buf()))?;
        let directory = open_dir_at(parent.as_raw_fd(), &leaf)?;
        let opened = identity_from_stat(&stat_fd(directory.as_raw_fd())?)
            .ok_or_else(|| RootedFsError::DestinationChanged(relative.to_path_buf()))?;
        if opened != created {
            return Err(RootedFsError::DestinationChanged(relative.to_path_buf()));
        }
        self.advance_namespace_directory(relative, parent.as_raw_fd(), directory.as_raw_fd())?;
        Ok(opened)
    }

    #[cfg(not(unix))]
    fn create_directory_path_blocking(&self, _relative: &Path) -> Result<EntryIdentity> {
        Err(RootedFsError::UnsupportedPlatform)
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
        let expected_identity = match authority {
            RemovalAuthority::Source(expected) => Some(expected),
            RemovalAuthority::Destination(expected) => expected
                .map(|identity| lineage.resolve(identity))
                .transpose()?,
        };
        let (parent, leaf) = self.open_parent_blocking(relative)?;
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
            // A vanished entry is idempotent success.
            if error.raw_os_error() == Some(libc::ENOENT) {
                return Ok(RemovalOutcome::AlreadyAbsent);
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
            return Err(RootedFsError::DestinationChanged(relative.to_path_buf()));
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
            .ok_or_else(|| RootedFsError::DestinationChanged(relative.to_path_buf()))?;
            if actual_identity != expected {
                return Err(RootedFsError::DestinationChanged(relative.to_path_buf()));
            }
        }

        self.verify_parent_binding_blocking(relative, &parent)?;
        let mut retired = match authority {
            RemovalAuthority::Source(_) => None,
            RemovalAuthority::Destination(expected) => OldDestinationObservation::capture(
                parent.as_raw_fd(),
                &leaf,
                relative,
                expected.map_or(
                    HeldDestinationExpectation::Unverified,
                    HeldDestinationExpectation::Unchanged,
                ),
                lineage,
                RetirementStep::Unlink,
                self.local_source_effects.as_ref(),
            )?,
        };
        self.require_source_effect_blocking(SourceEffect {
            kind: SourceEffectKind::NamespaceRetirement,
            parent: parent.as_raw_fd(),
            name: &leaf,
            object: None,
            path: relative,
        })?;
        let _permit = admit()?;
        if let Some(old) = &retired {
            self.verify_parent_binding_blocking(relative, &parent)?;
            let named = stat_at_optional(parent.as_raw_fd(), &leaf)?
                .ok_or_else(|| RootedFsError::DestinationChanged(relative.to_path_buf()))?;
            old.verify(&named, relative)?;
        }
        if matches!(authority, RemovalAuthority::Source(_)) {
            self.verify_source_root_path_blocking()?;
        }
        match unlink_at(parent.as_raw_fd(), &leaf, is_directory) {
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
            // A vanished entry is idempotent success.
            Err(RootedFsError::Io(error)) if error.raw_os_error() == Some(libc::ENOENT) => {
                Ok(RemovalOutcome::AlreadyAbsent)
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

    /// Unobserved single-field APIs capture an expectation, then use the same
    /// held-FD validation/effect guard as an observed multi-field request.
    fn write_preservation_blocking(
        &self,
        relative: &RelativePath,
        kind: EntryKind,
        preservation: &MetadataPreservation<'_>,
    ) -> Result<()> {
        preservation.validate()?;
        let expected = self
            .path_identity_blocking(relative)?
            .filter(|(actual, _)| *actual == kind)
            .ok_or_else(|| RootedFsError::DestinationChanged(relative.as_path().to_path_buf()))?
            .1;
        self.apply_observed_preservation_blocking(
            relative,
            kind,
            expected,
            None,
            None,
            preservation,
        )
        .map(|_| ())
    }

    #[cfg(all(unix, feature = "acl"))]
    fn read_acl_from_file(&self, file: &File) -> Result<Option<String>> {
        let entries = read_acl_entries_fd(file)?;
        if entries.is_empty() {
            return Ok(None);
        }
        check_acl_text_bounded(exacl::to_string(&entries)?)
    }

    #[cfg(all(unix, not(feature = "acl")))]
    fn read_acl_from_file(&self, _file: &File) -> Result<Option<String>> {
        Err(RootedFsError::AclUnsupported(
            "ACL preservation requires the acl feature; rebuild with --features acl",
        ))
    }

    #[cfg(not(unix))]
    fn read_acl_from_file(&self, _file: &File) -> Result<Option<String>> {
        Err(RootedFsError::UnsupportedPlatform)
    }

    /// Open one file or directory leaf for descriptor-based attribute access.
    /// The parent is resolved without following peer-controlled symlinks and
    /// the leaf is opened without following a symlink, so both reading and
    /// writing attributes stay confined to the held root.
    #[cfg(unix)]
    fn open_xattr_entry_blocking(&self, relative: &Path, kind: EntryKind) -> Result<File> {
        let (parent, leaf) = self.open_parent_blocking(relative)?;
        let file = match kind {
            EntryKind::File => {
                let file = open_file_at(parent.as_raw_fd(), &leaf)?;
                if !file.metadata()?.file_type().is_file() {
                    return Err(RootedFsError::NotRegularFile(relative.to_path_buf()));
                }
                file
            }
            EntryKind::Directory => {
                let directory = open_dir_at(parent.as_raw_fd(), &leaf)?;
                self.verify_namespace_directory(relative, directory.as_raw_fd())?;
                File::from(directory)
            }
            EntryKind::Symlink => return Err(RootedFsError::UnsupportedSymlinkXattrs),
        };
        Ok(file)
    }

    #[cfg(unix)]
    fn verify_metadata_binding_blocking(
        &self,
        relative: &Path,
        file: &File,
        kind: EntryKind,
    ) -> Result<()> {
        let path = RelativePath::new(relative.to_path_buf())
            .map_err(|_| RootedFsError::InvalidRelativePath)?;
        if kind == EntryKind::Directory {
            self.verify_namespace_directory(relative, file.as_raw_fd())?;
        }
        let held = identity_from_stat(&stat_fd(file.as_raw_fd())?)
            .ok_or_else(|| RootedFsError::DestinationChanged(relative.to_path_buf()))?;
        if self.path_identity_blocking(&path)? != Some((kind, held)) {
            return Err(RootedFsError::DestinationChanged(relative.to_path_buf()));
        }
        Ok(())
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
fn next_temp_name() -> OsString {
    let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    OsString::from(format!(".sy-stage-{}-{id}", std::process::id()))
}

#[cfg(unix)]
fn component_cstring(component: &OsStr) -> Result<CString> {
    CString::new(component.as_bytes()).map_err(|_| RootedFsError::PathContainsNul)
}

#[cfg(unix)]
fn open_dir_at(parent: RawFd, component: &OsStr) -> Result<OwnedFd> {
    let component = component_cstring(component)?;
    let fd = unsafe {
        // SAFETY: `parent` remains open for this call and `component` is a live
        // NUL-terminated single component. O_NOFOLLOW prevents a raced parent
        // symlink from redirecting traversal.
        libc::openat(
            parent,
            component.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe {
        // SAFETY: successful `openat` returned a fresh owned descriptor.
        OwnedFd::from_raw_fd(fd)
    })
}

#[cfg(unix)]
fn create_private_staging_dir_at(
    rooted: &RootedFs,
    parent: RawFd,
    component: &OsStr,
) -> Result<OwnedFd> {
    let name = component_cstring(component)?;
    let result = unsafe {
        // SAFETY: `parent` is a held directory descriptor and `name` is a live
        // single component. The directory is created beneath that descriptor.
        libc::mkdirat(parent, name.as_ptr(), 0o700)
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    #[cfg(test)]
    rooted.pause_mutation(PublicationPausePoint::AfterPrivateDirectoryCreation);

    let created = match stat_at_no_follow(parent, component) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Err(RootedFsError::StagingPreparationCleanupFailed {
                operation: error.to_string(),
                cleanup: "could not identify the created directory; left its name untouched"
                    .to_string(),
            });
        }
    };
    // Do not mutate or remove a same-name replacement if another actor raced
    // the mkdirat/openat interval.
    // SAFETY: `geteuid` reads effective process credentials without pointers.
    let effective_uid = unsafe { libc::geteuid() };
    if created.st_mode & libc::S_IFMT != libc::S_IFDIR || created.st_uid != effective_uid {
        return Err(RootedFsError::StagingDirectoryChanged);
    }

    let directory = match open_dir_at(parent, component) {
        Ok(directory) => directory,
        Err(error) => {
            return Err(RootedFsError::StagingPreparationCleanupFailed {
                operation: error.to_string(),
                cleanup: "could not hold the created directory; left its name untouched"
                    .to_string(),
            });
        }
    };
    let opened = match stat_fd(directory.as_raw_fd()) {
        Ok(metadata) => metadata,
        Err(error) if rooted.local_source_effects.is_some() => {
            return Err(RootedFsError::StagingPreparationCleanupFailed {
                operation: error.to_string(),
                cleanup: "acquired directory is not SOURCE-qualified; left its name untouched"
                    .into(),
            });
        }
        Err(error) => {
            return Err(cleanup_staging_directory_preparation(
                error,
                parent,
                directory.as_raw_fd(),
                component,
            ));
        }
    };
    if opened.st_dev != created.st_dev || opened.st_ino != created.st_ino {
        return Err(RootedFsError::StagingDirectoryChanged);
    }
    // mkdir does not return a creator FD. A first stat/open may have acquired a
    // substituted SOURCE directory, so parent admission cannot authorize its
    // ACL isolation, child creation, or failure cleanup. Failed qualification
    // deliberately leaves the unowned name untouched.
    rooted.require_source_effect_blocking(SourceEffect {
        kind: SourceEffectKind::PrivateDirectoryMetadata,
        parent,
        name: component,
        object: Some(directory.as_raw_fd()),
        path: Path::new(component),
    })?;
    if let Err(error) = make_staging_directory_private(parent, directory.as_raw_fd()) {
        return match remove_owned_staging_dir_at(parent, directory.as_raw_fd(), component) {
            Ok(()) => Err(error),
            Err(cleanup) => Err(RootedFsError::StagingPreparationCleanupFailed {
                operation: error.to_string(),
                cleanup: cleanup.to_string(),
            }),
        };
    }
    Ok(directory)
}

#[cfg(unix)]
fn cleanup_staging_directory_preparation(
    operation: RootedFsError,
    parent: RawFd,
    staging_dir: RawFd,
    staging_dir_name: &OsStr,
) -> RootedFsError {
    match remove_owned_staging_dir_at(parent, staging_dir, staging_dir_name) {
        Ok(()) => operation,
        Err(cleanup) => RootedFsError::StagingPreparationCleanupFailed {
            operation: operation.to_string(),
            cleanup: cleanup.to_string(),
        },
    }
}

#[cfg(unix)]
fn verify_staging_file_group(parent: RawFd, file: &File) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let parent = stat_fd(parent)?;
    if parent.st_mode & libc::S_ISGID != 0 && file.metadata()?.gid() != parent.st_gid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "staged file did not inherit its setgid destination group",
        )
        .into());
    }
    Ok(())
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
fn stat_at_optional(parent: RawFd, component: &OsStr) -> Result<Option<libc::stat>> {
    let component = component_cstring(component)?;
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
fn stat_at_no_follow(parent: RawFd, component: &OsStr) -> Result<libc::stat> {
    stat_at(parent, component, libc::AT_SYMLINK_NOFOLLOW)
}

#[cfg(unix)]
fn stat_at(parent: RawFd, component: &OsStr, flags: libc::c_int) -> Result<libc::stat> {
    let component = component_cstring(component)?;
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

#[cfg(unix)]
fn stat_fd(fd: RawFd) -> Result<libc::stat> {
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
fn make_staging_directory_private(parent: RawFd, fd: RawFd) -> Result<()> {
    let initial = stat_fd(fd)?;
    let parent_metadata = stat_fd(parent)?;
    // SAFETY: `geteuid` reads effective process credentials without pointers.
    let effective_uid = unsafe { libc::geteuid() };
    if initial.st_uid != effective_uid || initial.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(RootedFsError::StagingDirectoryChanged);
    }

    // macOS inherited allow ACEs are not constrained by POSIX mode bits.
    // Linux's inherited access-ACL mask is bounded by the 0700 mkdir mode, but
    // a copied default ACL would be inherited by the staged file and could be
    // widened later by its final chmod. Clear it before creating file content.
    // mkdirat applies the requested owner-only mode while inheriting the
    // filesystem's setgid/group policy. Avoid chmod: nonmembers can lose the
    // setgid bit even when they are allowed to create entries in that parent.
    let expected_mode = 0o700 | (initial.st_mode & libc::S_ISGID);
    if initial.st_mode & 0o7777 != expected_mode
        || (parent_metadata.st_mode & libc::S_ISGID != 0
            && initial.st_gid != parent_metadata.st_gid)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "staging directory did not retain private permissions and inherited group ownership",
        )
        .into());
    }

    #[cfg(target_os = "linux")]
    clear_linux_default_acl(fd)?;
    #[cfg(target_os = "macos")]
    clear_macos_acl(fd)?;

    let secured = stat_fd(fd)?;
    if secured.st_mode & 0o7777 != expected_mode
        || secured.st_uid != effective_uid
        || secured.st_gid != initial.st_gid
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "staging directory permissions or ownership changed during ACL isolation",
        )
        .into());
    }
    Ok(())
}

#[cfg(unix)]
fn remove_owned_staging_dir_at(parent: RawFd, staging_dir: RawFd, component: &OsStr) -> Result<()> {
    let mut held = MaybeUninit::<libc::stat>::zeroed();
    let result = unsafe {
        // SAFETY: `staging_dir` is the held directory descriptor and `held` is
        // writable storage for fstat's complete result.
        libc::fstat(staging_dir, held.as_mut_ptr())
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let held = unsafe {
        // SAFETY: reserved fields were zeroed; fstat initialized the result fields.
        held.assume_init()
    };
    let Some(named) = stat_at_optional(parent, component)? else {
        return if held.st_nlink == 0 {
            Ok(())
        } else {
            Err(RootedFsError::StagingDirectoryChanged)
        };
    };
    if named.st_dev != held.st_dev
        || named.st_ino != held.st_ino
        || named.st_mode & libc::S_IFMT != libc::S_IFDIR
    {
        return Err(RootedFsError::StagingDirectoryChanged);
    }

    // A hostile concurrent rename can still race this final identity check;
    // portable unlinkat has no inode-compare-and-delete operation.
    match unlink_at(parent, component, true) {
        Ok(()) => Ok(()),
        Err(RootedFsError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            let after = stat_fd(staging_dir)?;
            if after.st_nlink == 0 {
                Ok(())
            } else {
                Err(RootedFsError::StagingDirectoryChanged)
            }
        }
        Err(error) => Err(error),
    }
}

#[cfg(target_os = "linux")]
fn clear_linux_default_acl(fd: RawFd) -> Result<()> {
    let name =
        CString::new("system.posix_acl_default").map_err(|_| RootedFsError::PathContainsNul)?;
    let result = unsafe {
        // SAFETY: `fd` is the live staging-directory descriptor and `name` is
        // a NUL-terminated xattr name valid for the duration of this syscall.
        libc::fremovexattr(fd, name.as_ptr())
    };
    if result == 0 {
        return Ok(());
    }

    let error = std::io::Error::last_os_error();
    let code = error.raw_os_error();
    if code == Some(libc::ENODATA) || code == Some(libc::ENOTSUP) || code == Some(libc::EOPNOTSUPP)
    {
        Ok(())
    } else {
        Err(error.into())
    }
}

#[cfg(target_os = "macos")]
fn clear_macos_acl(fd: RawFd) -> Result<()> {
    use std::ffi::c_void;

    unsafe extern "C" {
        fn acl_get_fd(fd: libc::c_int) -> *mut c_void;
        fn acl_init(count: libc::c_int) -> *mut c_void;
        fn acl_set_fd(fd: libc::c_int, acl: *mut c_void) -> libc::c_int;
        fn acl_free(object: *mut c_void) -> libc::c_int;
    }

    let inherited = unsafe {
        // SAFETY: `fd` is the live staging directory descriptor.
        acl_get_fd(fd)
    };
    if inherited.is_null() {
        let error = std::io::Error::last_os_error();
        let code = error.raw_os_error();
        if code == Some(libc::ENOENT)
            || code == Some(libc::ENOTSUP)
            || code == Some(libc::EOPNOTSUPP)
        {
            // No extended ACL is present or supported; owner-only mode remains
            // the complete access-control mechanism on this filesystem.
            return Ok(());
        }
        return Err(error.into());
    }
    unsafe {
        // SAFETY: `inherited` was returned by `acl_get_fd` and is freed exactly once.
        acl_free(inherited);
    }

    let acl = unsafe {
        // SAFETY: `acl_init(0)` allocates an empty ACL object owned by this call.
        acl_init(0)
    };
    if acl.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    let result = unsafe {
        // SAFETY: `fd` is the live staging directory descriptor and `acl` is a
        // valid empty ACL; the call replaces inherited ACEs on this directory.
        acl_set_fd(fd, acl)
    };
    let error = (result != 0).then(std::io::Error::last_os_error);
    unsafe {
        // SAFETY: `acl` was returned by `acl_init` and is freed exactly once.
        acl_free(acl);
    }
    if let Some(error) = error {
        return Err(error.into());
    }
    Ok(())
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

#[cfg(unix)]
fn open_file_at(parent: RawFd, component: &OsStr) -> Result<File> {
    let component = component_cstring(component)?;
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
}

#[cfg(unix)]
fn create_staging_file_at(parent: RawFd, component: &OsStr) -> Result<File> {
    let component = component_cstring(component)?;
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

#[cfg(unix)]
fn apply_fd_metadata(fd: RawFd, unix_mode: Option<u32>, modified: Option<Timestamp>) -> Result<()> {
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
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_symlink_at(parent: RawFd, component: &OsStr, relative: &Path) -> Result<()> {
    let component = component_cstring(component)?;
    let mut stat = MaybeUninit::<libc::stat>::zeroed();
    let result = unsafe {
        // SAFETY: `parent` is live, `component` is a live single component, and
        // `stat` points to writable storage for one libc::stat value.
        libc::fstatat(
            parent,
            component.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let stat = unsafe {
        // SAFETY: successful fstatat initialized the stat buffer.
        stat.assume_init()
    };
    if stat.st_mode & libc::S_IFMT != libc::S_IFLNK {
        return Err(RootedFsError::EntryKindMismatch {
            path: relative.to_path_buf(),
            expected: EntryKind::Symlink,
        });
    }
    Ok(())
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn set_symlink_mtime_at(parent: RawFd, component: &OsStr, modified: Timestamp) -> Result<()> {
    let component = component_cstring(component)?;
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
}

#[cfg(unix)]
#[allow(
    clippy::useless_conversion,
    reason = "retain checked conversion to the native timespec field across Unix ABIs"
)]
fn modified_timespecs(modified: Timestamp) -> Result<[libc::timespec; 2]> {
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
fn link_at(
    source_parent: RawFd,
    source_leaf: &OsStr,
    dest_parent: RawFd,
    dest_leaf: &OsStr,
) -> Result<()> {
    let source = component_cstring(source_leaf)?;
    let dest = component_cstring(dest_leaf)?;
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
}

#[cfg(unix)]
fn rename_between_at(
    source_parent: RawFd,
    source: &OsStr,
    destination_parent: RawFd,
    destination: &OsStr,
) -> Result<()> {
    let source = component_cstring(source)?;
    let destination = component_cstring(destination)?;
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
}

#[cfg(target_os = "linux")]
fn rename_noreplace_at(
    source_parent: RawFd,
    source: &OsStr,
    destination_parent: RawFd,
    destination: &OsStr,
) -> Result<bool> {
    let source = component_cstring(source)?;
    let destination = component_cstring(destination)?;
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
        Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP | libc::ENOTSUP)
    ) {
        return Ok(false);
    }
    Err(error.into())
}

#[cfg(target_os = "macos")]
fn rename_noreplace_at(
    source_parent: RawFd,
    source: &OsStr,
    destination_parent: RawFd,
    destination: &OsStr,
) -> Result<bool> {
    let source = component_cstring(source)?;
    let destination = component_cstring(destination)?;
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
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn rename_noreplace_at(
    _source_parent: RawFd,
    _source: &OsStr,
    _destination_parent: RawFd,
    _destination: &OsStr,
) -> Result<bool> {
    Ok(false)
}

#[cfg(target_os = "linux")]
fn rename_exchange_at(
    source_parent: RawFd,
    source: &OsStr,
    destination_parent: RawFd,
    destination: &OsStr,
) -> Result<()> {
    let source = component_cstring(source)?;
    let destination = component_cstring(destination)?;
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
}

#[cfg(target_os = "macos")]
fn rename_exchange_at(
    source_parent: RawFd,
    source: &OsStr,
    destination_parent: RawFd,
    destination: &OsStr,
) -> Result<()> {
    let source = component_cstring(source)?;
    let destination = component_cstring(destination)?;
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
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn rename_exchange_at(
    _source_parent: RawFd,
    _source: &OsStr,
    _destination_parent: RawFd,
    _destination: &OsStr,
) -> Result<()> {
    Err(RootedFsError::UnsupportedPlatform)
}

#[cfg(unix)]
fn unlink_at(parent: RawFd, component: &OsStr, is_directory: bool) -> Result<()> {
    let component = component_cstring(component)?;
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
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::fs::MetadataExt;

    fn relative(path: &str) -> RelativePath {
        RelativePath::new(PathBuf::from(path)).unwrap()
    }

    /// Keep only the caller's attribute namespace. macOS attaches
    /// `com.apple.provenance` to freshly written files, so tests must not
    /// assume the file has exactly the attributes they set.
    fn user_xattrs(xattrs: Vec<(OsString, Vec<u8>)>) -> Vec<(OsString, Vec<u8>)> {
        xattrs
            .into_iter()
            .filter(|(name, _)| name.to_string_lossy().starts_with("user."))
            .collect()
    }

    #[test]
    fn owned_hardlink_effects_preserve_ownership_and_native_stat_flags() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let alias = root.path().join("alias");
        std::fs::write(&source, b"bytes").unwrap();
        let held = File::open(&source).unwrap();
        let before =
            hardlink_state_from_stat(&stat_fd(held.as_raw_fd()).unwrap(), &source).unwrap();
        std::fs::hard_link(&source, &alias).unwrap();
        let linked =
            hardlink_state_from_stat(&stat_fd(held.as_raw_fd()).unwrap(), &source).unwrap();
        assert!(after_own_link(before, linked));
        std::fs::remove_file(&alias).unwrap();
        let unlinked =
            hardlink_state_from_stat(&stat_fd(held.as_raw_fd()).unwrap(), &source).unwrap();
        assert!(after_own_unlink(linked, unlinked));
        for (original, effect, is_link) in [(before, linked, true), (linked, unlinked, false)] {
            // Scratch encoding must retain the same ownership authority too.
            assert_eq!(
                HardlinkSourceState::decode(&effect.encode()).unwrap(),
                effect
            );
            for changed in [
                HardlinkSourceState {
                    uid: effect.uid ^ 1,
                    ..effect
                },
                HardlinkSourceState {
                    gid: effect.gid ^ 1,
                    ..effect
                },
                HardlinkSourceState {
                    flags: effect.flags ^ 1,
                    ..effect
                },
            ] {
                assert!(!if is_link {
                    after_own_link(original, changed)
                } else {
                    after_own_unlink(original, changed)
                });
            }
        }
    }

    #[tokio::test]
    async fn backup_copy_rejects_stale_identity_before_creating_parents() {
        for external in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let backup = tempfile::tempdir().unwrap();
            std::fs::write(root.path().join("source"), b"scanned").unwrap();
            let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
            let source = relative("source");
            let (_, expected) = rooted.path_identity_blocking(&source).unwrap().unwrap();
            std::fs::write(root.path().join("source"), b"changed after scan").unwrap();
            let destination = if external {
                backup.path().join("missing/file")
            } else {
                root.path().join("missing/file")
            };
            let result = if external {
                rooted.backup_file_blocking(&source, &destination, expected)
            } else {
                rooted.copy_file_blocking(&source, &relative("missing/file"), expected)
            };
            assert!(matches!(result, Err(RootedFsError::CopySourceChanged(_))));
            assert!(!destination.parent().unwrap().exists());
            assert_eq!(
                std::fs::read(root.path().join("source")).unwrap(),
                b"changed after scan"
            );
        }
    }

    #[tokio::test]
    async fn backup_source_binding_revalidates_held_file_and_parent() {
        for moved_parent in [false, true] {
            let root = tempfile::tempdir().unwrap();
            std::fs::create_dir(root.path().join("dir")).unwrap();
            std::fs::write(root.path().join("dir/source"), b"scanned").unwrap();
            std::fs::write(root.path().join("backup"), b"previous backup").unwrap();
            let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
            let source = relative("dir/source");
            let (_, expected) = rooted.path_identity_blocking(&source).unwrap().unwrap();
            let binding = rooted.bind_copy_source(source.as_path(), expected).unwrap();
            if moved_parent {
                std::fs::rename(root.path().join("dir"), root.path().join("moved")).unwrap();
                std::fs::create_dir(root.path().join("dir")).unwrap();
            }
            std::fs::write(root.path().join("dir/source"), b"raced").unwrap();
            assert!(matches!(
                binding.copy_to(&rooted, Path::new("backup")),
                Err(RootedFsError::CopySourceChanged(_))
            ));
            assert_eq!(
                std::fs::read(root.path().join("backup")).unwrap(),
                b"previous backup"
            );
            assert_eq!(
                std::fs::read(root.path().join("dir/source")).unwrap(),
                b"raced"
            );
        }
    }

    #[tokio::test]
    async fn backup_cannot_replace_its_own_source() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("source"), b"precious").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let source = relative("source");
        std::fs::hard_link(root.path().join("source"), root.path().join("linked")).unwrap();
        // Adding a hardlink changes ctime, so observe the new stable identity.
        let (_, expected) = rooted.path_identity_blocking(&source).unwrap().unwrap();
        let (rooted, namespace) = rooted.with_namespace_qualification().await.unwrap();
        crate::engine::namespace::NamespaceQualification::seal(&namespace)
            .await
            .unwrap();
        for destination in [&source, &relative("linked")] {
            assert!(matches!(
                rooted.copy_file_blocking(&source, destination, expected),
                Err(RootedFsError::BackupAliasesSource(_))
            ));
        }
        assert_eq!(
            std::fs::read(root.path().join("source")).unwrap(),
            b"precious"
        );
        assert_eq!(
            std::fs::read(root.path().join("linked")).unwrap(),
            b"precious"
        );
    }

    #[tokio::test]
    async fn opens_nested_regular_file_beneath_held_root() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("dir/file"), b"inside").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        let mut file = rooted.open_regular_blocking(&relative("dir/file")).unwrap();
        let mut contents = String::new();
        file.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "inside");
    }

    #[tokio::test]
    async fn refuses_parent_symlink_escape() {
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::write(outside.path().join("secret"), b"outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        assert!(rooted
            .open_regular_blocking(&relative("escape/secret"))
            .is_err());
    }

    #[tokio::test]
    async fn refuses_symlink_leaf() {
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::write(outside.path().join("secret"), b"outside").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), root.path().join("leaf"))
            .unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        assert!(rooted.open_regular_blocking(&relative("leaf")).is_err());
    }

    #[tokio::test]
    async fn staged_file_is_invisible_until_atomic_commit() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("dir/file"), b"old").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        let mut staged = rooted
            .begin_staged_file_blocking(&relative("dir/file"))
            .unwrap();
        staged.file_mut().write_all(b"new").unwrap();
        assert_eq!(std::fs::read(root.path().join("dir/file")).unwrap(), b"old");
        staged.commit().unwrap();
        assert_eq!(std::fs::read(root.path().join("dir/file")).unwrap(), b"new");
    }

    #[cfg(all(target_os = "linux", feature = "acl"))]
    #[tokio::test]
    async fn inherited_linux_default_acl_is_not_published_with_staged_file() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"old").unwrap();
        let mut inherited = exacl::from_mode(0o777);
        inherited.push(exacl::AclEntry::allow_user(
            "2147483646",
            exacl::Perm::READ,
            exacl::Flag::empty(),
        ));
        exacl::setfacl(
            &[root.path()],
            &inherited,
            Some(exacl::AclOption::DEFAULT_ACL),
        )
        .unwrap();

        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let mut staged = rooted
            .begin_staged_file_blocking(&relative("file"))
            .unwrap();
        staged.file_mut().write_all(b"new").unwrap();
        staged.apply_metadata_blocking(Some(0o644), None).unwrap();

        let staging_path = root.path().join(&staged.namespace.staging_dir_name);
        let staged_acl = exacl::to_string(
            &exacl::getfacl(staging_path.join(&staged.namespace.temp_name), None).unwrap(),
        )
        .unwrap();
        assert!(!staged_acl.contains("2147483646"));
        staged.commit().unwrap();

        let committed_acl =
            exacl::to_string(&exacl::getfacl(root.path().join("file"), None).unwrap()).unwrap();
        assert!(!committed_acl.contains("2147483646"));
    }

    #[tokio::test]
    async fn staged_commit_rejects_destination_replacement_through_held_parent() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"old").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let (_, identity) = rooted
            .path_identity_blocking(&relative("file"))
            .unwrap()
            .unwrap();
        let mut staged = rooted
            .begin_staged_file_with_expectation_blocking(
                &relative("file"),
                ExpectedDestination::Unchanged(identity),
            )
            .unwrap();
        staged.file_mut().write_all(b"new").unwrap();

        let replacement = root.path().join("replacement");
        std::fs::write(&replacement, b"raced").unwrap();
        std::fs::rename(replacement, root.path().join("file")).unwrap();

        assert!(matches!(
            staged.commit(),
            Err(RootedFsError::DestinationChanged(_))
        ));
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"raced");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn staged_commit_refuses_parent_moved_outside_root() {
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("dir/file"), b"old").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let mut staged = rooted
            .begin_staged_file_blocking(&relative("dir/file"))
            .unwrap();
        staged.file_mut().write_all(b"new").unwrap();

        let moved_parent = outside.path().join("moved-dir");
        std::fs::rename(root.path().join("dir"), &moved_parent).unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("dir/file"), b"replacement").unwrap();

        assert!(matches!(
            staged.commit(),
            Err(RootedFsError::DestinationChanged(_))
        ));
        assert_eq!(std::fs::read(moved_parent.join("file")).unwrap(), b"old");
        assert_eq!(
            std::fs::read(root.path().join("dir/file")).unwrap(),
            b"replacement"
        );
        assert_eq!(std::fs::read_dir(&moved_parent).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn failed_commit_reports_unowned_staging_cleanup_pending() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"old").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let (_, identity) = rooted
            .path_identity_blocking(&relative("file"))
            .unwrap()
            .unwrap();
        let mut staged = rooted
            .begin_staged_file_with_expectation_blocking(
                &relative("file"),
                ExpectedDestination::Unchanged(identity),
            )
            .unwrap();
        staged.file_mut().write_all(b"new").unwrap();

        let staging_path = root.path().join(&staged.namespace.staging_dir_name);
        let moved_path = root.path().join("moved-stage");
        std::fs::rename(&staging_path, &moved_path).unwrap();
        std::fs::create_dir(&staging_path).unwrap();
        std::fs::write(root.path().join("replacement"), b"raced").unwrap();
        std::fs::rename(root.path().join("replacement"), root.path().join("file")).unwrap();

        assert!(matches!(
            staged.commit(),
            Err(RootedFsError::StagingOperationAbortFailed { .. })
        ));
        assert!(staging_path.is_dir());
        assert!(moved_path.is_dir());
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"raced");
    }

    #[tokio::test]
    async fn staged_abort_reports_relocated_private_directory() {
        let root = tempfile::TempDir::new().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let staged = rooted
            .begin_staged_file_blocking(&relative("file"))
            .unwrap();
        let relocated = root.path().join("relocated-stage");
        std::fs::rename(
            root.path().join(&staged.namespace.staging_dir_name),
            &relocated,
        )
        .unwrap();

        assert!(matches!(
            staged.abort(),
            Err(RootedFsError::StagingAbortFailed {
                directory: Some(_),
                ..
            })
        ));
        assert!(relocated.is_dir());
        // The original parent/name no longer owns this namespace. Even its
        // genuine creator FD must not authorize child deletion after relocation.
        assert!(relocated.join("contents").is_file());
        std::fs::remove_file(relocated.join("contents")).unwrap();
        std::fs::remove_dir(relocated).unwrap();
    }

    #[tokio::test]
    async fn staged_abort_reports_success_after_owned_cleanup() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"old").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let mut staged = rooted
            .begin_staged_file_blocking(&relative("file"))
            .unwrap();
        staged.file_mut().write_all(b"new").unwrap();

        staged.abort().unwrap();
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn closed_publication_admission_aborts_staging() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"old").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let mut staged = rooted
            .begin_staged_file_blocking(&relative("file"))
            .unwrap();
        staged.file_mut().write_all(b"new").unwrap();
        let admission = Arc::new(PublicationAdmission::default());
        admission.close();

        assert!(matches!(
            staged.commit_with_admission(&admission),
            Err(RootedFsError::CommitCancelled)
        ));
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn permissive_staged_mode_remains_behind_private_directory() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"old").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let mut staged = rooted
            .begin_staged_file_blocking(&relative("file"))
            .unwrap();
        staged.file_mut().write_all(b"new").unwrap();
        staged.apply_metadata_blocking(Some(0o777), None).unwrap();

        let staging_path = root.path().join(&staged.namespace.staging_dir_name);
        assert_eq!(
            std::fs::metadata(&staging_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(staging_path.join(&staged.namespace.temp_name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o777
        );
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"old");

        staged.commit().unwrap();
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"new");
        assert!(!staging_path.exists());
    }

    #[cfg(all(target_os = "macos", feature = "acl"))]
    #[tokio::test]
    async fn inherited_macos_acl_is_cleared_on_private_staging_directory() {
        let root = tempfile::TempDir::new().unwrap();
        // SAFETY: `getuid` reads process credentials and has no pointer arguments.
        let uid = unsafe { libc::getuid() };
        let inherited = exacl::AclEntry::allow_user(
            &uid.to_string(),
            exacl::Perm::READ | exacl::Perm::EXECUTE | exacl::Perm::READATTR,
            exacl::Flag::FILE_INHERIT | exacl::Flag::DIRECTORY_INHERIT,
        );
        exacl::setfacl(&[root.path()], &[inherited], None).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let staged = rooted
            .begin_staged_file_blocking(&relative("file"))
            .unwrap();

        let directory_acl =
            acl_macos::read_fd_entries(staged.namespace.staging_dir_fd.as_raw_fd()).unwrap();
        let file_acl = acl_macos::read_fd_entries(staged.file.as_raw_fd()).unwrap();
        assert!(directory_acl.is_empty());
        assert!(file_acl.is_empty());
        drop(staged);
    }

    #[tokio::test]
    async fn staging_preserves_setgid_parent_group_inheritance() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let root = tempfile::TempDir::new().unwrap();
        let parent = root.path().join("shared");
        std::fs::create_dir(&parent).unwrap();
        if let Some(group) = supplementary_group_other_than_effective() {
            std::os::unix::fs::chown(&parent, None, Some(group)).unwrap();
        }
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o2770)).unwrap();
        let parent_metadata = std::fs::metadata(&parent).unwrap();
        let parent_gid = parent_metadata.gid();
        let _parent_setgid = parent_metadata.mode() & 0o2000;
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let mut staged = rooted
            .begin_staged_file_blocking(&relative("shared/file"))
            .unwrap();
        let staging_path = parent.join(&staged.namespace.staging_dir_name);

        let staging_mode = std::fs::metadata(&staging_path)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(staging_mode & 0o700, 0o700);
        assert_eq!(staging_mode & 0o077, 0);
        #[cfg(target_os = "linux")]
        assert_eq!(staging_mode & 0o2000, _parent_setgid);
        assert_eq!(std::fs::metadata(&staging_path).unwrap().gid(), parent_gid);
        assert_eq!(staged.file.metadata().unwrap().gid(), parent_gid);
        staged.file_mut().write_all(b"new").unwrap();
        staged.commit().unwrap();
        assert_eq!(
            std::fs::metadata(parent.join("file")).unwrap().gid(),
            parent_gid
        );
    }

    fn supplementary_group_other_than_effective() -> Option<libc::gid_t> {
        // SAFETY: a zero-sized getgroups query has no output pointer and only
        // asks for the number of supplementary groups.
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        if count <= 0 {
            return None;
        }
        let mut groups = vec![0; count as usize];
        // SAFETY: `groups` has `count` writable gid_t slots, matching the size.
        let written = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
        if written < 0 {
            return None;
        }
        groups.truncate(written as usize);
        // SAFETY: getegid reads process credentials and has no pointer arguments.
        let effective = unsafe { libc::getegid() };
        groups.into_iter().find(|group| *group != effective)
    }

    #[tokio::test]
    async fn staging_cleanup_never_removes_replacement_directory() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"old").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let mut staged = rooted
            .begin_staged_file_blocking(&relative("file"))
            .unwrap();
        staged.file_mut().write_all(b"new").unwrap();
        let staging_path = root.path().join(&staged.namespace.staging_dir_name);
        let moved_path = root.path().join("moved-private-stage");
        std::fs::rename(&staging_path, &moved_path).unwrap();
        std::fs::create_dir(&staging_path).unwrap();

        assert!(matches!(
            staged.commit(),
            Err(RootedFsError::CommittedCleanupPending { .. })
        ));
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"new");
        assert!(staging_path.is_dir());
        assert_eq!(std::fs::read_dir(&staging_path).unwrap().count(), 0);
        assert!(moved_path.is_dir());
        assert_eq!(std::fs::read_dir(moved_path).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn staged_metadata_is_applied_before_atomic_commit() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"old").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let modified = Timestamp::new(1_600_000_000, 123_456_789).unwrap();

        let mut staged = rooted
            .begin_staged_file_blocking(&relative("file"))
            .unwrap();
        staged.file_mut().write_all(b"new").unwrap();
        staged
            .apply_metadata_blocking(Some(0), Some(modified))
            .unwrap();
        assert_eq!(staged.staged_hash_blocking().unwrap(), blake3::hash(b"new"));
        staged.commit().unwrap();

        let metadata = std::fs::metadata(root.path().join("file")).unwrap();
        assert_eq!(metadata.mode() & 0o7777, 0);
        assert_eq!(metadata.mtime(), modified.seconds());
        assert_eq!(metadata.mtime_nsec(), i64::from(modified.nanoseconds()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hardlink_publication_rejects_foreign_metadata_after_private_preparation() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let representative = root.path().join("a");
        std::fs::write(&representative, b"owned bytes").unwrap();
        xattr::set(&representative, "user.sy-owned", b"good").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let expected = rooted
            .path_identity_blocking(&relative("a"))
            .unwrap()
            .unwrap()
            .1;
        let (reached_tx, reached_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        // Skip private linkat admission; pause actual namespace publication.
        rooted.pause_mutation_at(
            1,
            PublicationPause {
                point: PublicationPausePoint::BeforeAdmission,
                reached: reached_tx,
                resume: resume_rx,
            },
        );
        let worker = tokio::task::spawn_blocking(move || {
            rooted.publish_hardlink_blocking(
                &relative("a"),
                &relative("b"),
                expected,
                ExpectedDestination::Absent,
            )
        });
        let reached = tokio::time::timeout(std::time::Duration::from_secs(5), reached_rx).await;
        let mutation = xattr::set(&representative, "user.sy-owned", b"bad");
        // Release and join before assertions, including a failed fixture edit.
        let _ = resume_tx.send(());
        let result = worker.await.unwrap();
        reached.unwrap().unwrap();
        mutation.unwrap();
        assert!(matches!(result, Err(RootedFsError::DestinationChanged(_))));
        assert!(!root.path().join("b").exists());
        assert_eq!(std::fs::metadata(&representative).unwrap().nlink(), 1);
        assert_eq!(std::fs::read(&representative).unwrap(), b"owned bytes");
        assert_eq!(
            xattr::get(&representative, "user.sy-owned").unwrap(),
            Some(b"bad".to_vec())
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn finalized_publication_rejects_foreign_changes_to_name_or_original_inode() {
        use std::io::Write;
        // The descriptor must retain its publication observation, not adopt
        // whatever state a foreign writer leaves on that same original inode.
        for replacement in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
            let path = relative("file");
            let mut staged = rooted.begin_staged_file_blocking(&path).unwrap();
            staged.file_mut().write_all(b"published").unwrap();
            let published = staged.commit().unwrap();
            if replacement {
                std::fs::rename(root.path().join("file"), root.path().join("owned")).unwrap();
                std::fs::write(root.path().join("file"), b"foreign").unwrap();
            } else {
                xattr::set(root.path().join("file"), "user.sy-foreign", b"changed").unwrap();
            }
            #[cfg(target_os = "macos")]
            let flags = Some(1); // UF_NODUMP must not reach foreign state, even on our inode.
            #[cfg(not(target_os = "macos"))]
            let flags = None;
            let error = published.finalize_blocking(flags).unwrap_err();
            assert!(matches!(
                error,
                RootedFsError::CommittedFinalizationFailed { .. }
            ));
            assert_eq!(
                std::fs::read(root.path().join("file")).unwrap(),
                if replacement {
                    &b"foreign"[..]
                } else {
                    &b"published"[..]
                }
            );
            if replacement {
                assert_eq!(
                    std::fs::read(root.path().join("owned")).unwrap(),
                    b"published"
                );
            } else {
                assert_eq!(
                    xattr::get(root.path().join("file"), "user.sy-foreign").unwrap(),
                    Some(b"changed".to_vec())
                );
            }
            #[cfg(target_os = "macos")]
            {
                use std::os::macos::fs::MetadataExt;
                assert_eq!(
                    std::fs::metadata(root.path().join("file"))
                        .unwrap()
                        .st_flags(),
                    0
                );
                if replacement {
                    assert_eq!(
                        std::fs::metadata(root.path().join("owned"))
                            .unwrap()
                            .st_flags(),
                        0
                    );
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn publication_flags_require_new_admission_after_namespace_commit() {
        use std::os::macos::fs::MetadataExt;
        // Native session roots and the local staged-writer's explicit admission
        // must both survive in the publication owner until flag finalization.
        for root_bound in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let mut rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
            let admission = Arc::new(PublicationAdmission::default());
            if root_bound {
                rooted.bind_session_mutations(Arc::clone(&admission), false);
            }
            let mut staged = rooted
                .begin_staged_file_blocking(&relative("file"))
                .unwrap();
            staged.file_mut().write_all(b"published").unwrap();
            let published = if root_bound {
                staged.commit()
            } else {
                staged.commit_with_admission(&admission)
            }
            .unwrap();
            admission.close();
            assert!(matches!(
                published.finalize_blocking(Some(libc::UF_NODUMP)),
                Err(RootedFsError::CommittedFinalizationFailed { .. })
            ));
            assert_eq!(
                std::fs::metadata(root.path().join("file"))
                    .unwrap()
                    .st_flags(),
                0
            );
            assert_eq!(
                std::fs::read(root.path().join("file")).unwrap(),
                b"published"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn committed_stage_cleanup_failure_is_not_reported_as_rollback() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"old").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let mut staged = rooted
            .begin_staged_file_blocking(&relative("file"))
            .unwrap();
        staged.file_mut().write_all(b"new").unwrap();
        let staging_path = root.path().join(&staged.namespace.staging_dir_name);
        std::fs::write(staging_path.join("unexpected"), b"keep").unwrap();

        let result = staged.commit();
        assert!(matches!(
            result,
            Err(RootedFsError::CommittedCleanupPending { .. })
        ));
        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"new");
        assert_eq!(
            std::fs::read(staging_path.join("unexpected")).unwrap(),
            b"keep"
        );
    }

    #[tokio::test]
    async fn hardlink_shares_inode_and_replaces_atomically() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("first"), b"shared").unwrap();
        std::fs::write(root.path().join("second"), b"replaced").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        rooted
            .create_hardlink_blocking(&relative("first"), &relative("linked"))
            .unwrap();
        let first = std::fs::metadata(root.path().join("first")).unwrap();
        let linked = std::fs::metadata(root.path().join("linked")).unwrap();
        assert_eq!(first.ino(), linked.ino());
        assert_eq!(
            std::fs::read(root.path().join("linked")).unwrap(),
            b"shared"
        );

        rooted
            .create_hardlink_blocking(&relative("first"), &relative("second"))
            .unwrap();
        let second = std::fs::metadata(root.path().join("second")).unwrap();
        assert_eq!(first.ino(), second.ino());
        assert_eq!(
            std::fs::read(root.path().join("second")).unwrap(),
            b"shared"
        );
    }

    #[tokio::test]
    async fn hardlink_refuses_symlink_source_and_parent_escape() {
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::write(outside.path().join("secret"), b"outside").unwrap();
        std::fs::write(root.path().join("real"), b"real").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), root.path().join("leaf"))
            .unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        assert!(rooted
            .create_hardlink_blocking(&relative("leaf"), &relative("linked"))
            .is_err());
        assert!(rooted
            .create_hardlink_blocking(&relative("escape/secret"), &relative("linked"))
            .is_err());
        assert!(!root.path().join("linked").exists());
        assert_eq!(
            std::fs::read(outside.path().join("secret")).unwrap(),
            b"outside"
        );
    }

    #[tokio::test]
    async fn rooted_metadata_updates_file_directory_and_symlink_without_following() {
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"data").unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(outside.path().join("target"), b"outside").unwrap();
        std::os::unix::fs::symlink(outside.path().join("target"), root.path().join("link"))
            .unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let file_time = Timestamp::new(1_600_000_001, 0).unwrap();
        let dir_time = Timestamp::new(1_600_000_002, 0).unwrap();
        let link_time = Timestamp::new(1_600_000_003, 0).unwrap();
        let outside_before = std::fs::metadata(outside.path().join("target"))
            .unwrap()
            .mtime();

        rooted
            .apply_metadata_blocking(
                &relative("file"),
                EntryKind::File,
                rooted
                    .path_identity_blocking(&relative("file"))
                    .unwrap()
                    .unwrap()
                    .1,
                Some(0o600),
                Some(file_time),
            )
            .unwrap();
        rooted
            .apply_metadata_blocking(
                &relative("dir"),
                EntryKind::Directory,
                rooted
                    .path_identity_blocking(&relative("dir"))
                    .unwrap()
                    .unwrap()
                    .1,
                Some(0o750),
                Some(dir_time),
            )
            .unwrap();
        rooted
            .apply_metadata_blocking(
                &relative("link"),
                EntryKind::Symlink,
                rooted
                    .path_identity_blocking(&relative("link"))
                    .unwrap()
                    .unwrap()
                    .1,
                None,
                Some(link_time),
            )
            .unwrap();

        let file = std::fs::metadata(root.path().join("file")).unwrap();
        assert_eq!(file.mode() & 0o7777, 0o600);
        assert_eq!(file.mtime(), file_time.seconds());
        let dir = std::fs::metadata(root.path().join("dir")).unwrap();
        assert_eq!(dir.mode() & 0o7777, 0o750);
        assert_eq!(dir.mtime(), dir_time.seconds());
        let link = std::fs::symlink_metadata(root.path().join("link")).unwrap();
        assert_eq!(link.mtime(), link_time.seconds());
        assert_eq!(
            std::fs::metadata(outside.path().join("target"))
                .unwrap()
                .mtime(),
            outside_before
        );
    }

    #[tokio::test]
    async fn rooted_metadata_refuses_parent_symlink_escape() {
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::write(outside.path().join("file"), b"outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let outside_metadata = std::fs::metadata(outside.path().join("file")).unwrap();
        let before = outside_metadata.mode();
        // A valid outside token must not grant access through a symlink ancestor.
        let outside_identity =
            crate::endpoint::local_identity::identity_for_metadata(&outside_metadata).unwrap();

        assert!(rooted
            .apply_metadata_blocking(
                &relative("escape/file"),
                EntryKind::File,
                outside_identity,
                Some(0o600),
                None,
            )
            .is_err());
        assert_eq!(
            std::fs::metadata(outside.path().join("file"))
                .unwrap()
                .mode(),
            before
        );
    }

    #[tokio::test]
    async fn rooted_xattrs_round_trip_and_mirror_removes_stale_values() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"data").unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let name = OsString::from("user.sy-test");
        let file = rooted.open_regular_blocking(&relative("file")).unwrap();
        // A successful exact request includes native fields (e.g. SELinux's
        // automatic label), changing only the intentional user attribute.
        let native_attrs = read_xattrs_from_file(&file).unwrap();
        let mut attrs = native_attrs.clone();
        attrs.push((name.clone(), b"one".to_vec()));

        rooted
            .write_xattrs_blocking(&relative("file"), EntryKind::File, &attrs)
            .unwrap();
        let written_identity = rooted
            .path_identity_blocking(&relative("file"))
            .unwrap()
            .unwrap()
            .1;
        assert_eq!(
            user_xattrs(
                rooted
                    .read_observed_xattrs_blocking(
                        &relative("file"),
                        EntryKind::File,
                        written_identity
                    )
                    .unwrap()
            ),
            vec![(name.clone(), b"one".to_vec())]
        );

        // Mirroring the original native set clears the stale user attribute.
        rooted
            .write_xattrs_blocking(&relative("file"), EntryKind::File, &native_attrs)
            .unwrap();
        let cleared_identity = rooted
            .path_identity_blocking(&relative("file"))
            .unwrap()
            .unwrap()
            .1;
        assert!(user_xattrs(
            rooted
                .read_observed_xattrs_blocking(&relative("file"), EntryKind::File, cleared_identity)
                .unwrap()
        )
        .is_empty());

        let directory_identity = rooted
            .path_identity_blocking(&relative("dir"))
            .unwrap()
            .unwrap()
            .1;
        let directory = rooted
            .open_xattr_entry_blocking(Path::new("dir"), EntryKind::Directory)
            .unwrap();
        let mut attrs = read_xattrs_from_file(&directory).unwrap();
        attrs.push((name.clone(), b"dir".to_vec()));
        rooted
            .finalize_directory_blocking(
                &relative("dir"),
                directory_identity,
                None,
                None,
                &DirectoryPreservation {
                    xattrs: Some(attrs),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            user_xattrs(
                rooted
                    .read_observed_xattrs_blocking(
                        &relative("dir"),
                        EntryKind::Directory,
                        directory_identity
                    )
                    .unwrap()
            ),
            vec![(name, b"dir".to_vec())]
        );
    }

    #[tokio::test]
    async fn open_file_xattrs_stay_bound_after_path_replacement() {
        let root = tempfile::TempDir::new().unwrap();
        let path = root.path().join("file");
        std::fs::write(&path, b"scanned source").unwrap();
        xattr::set(&path, "user.sy-source", b"scanned").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let opened = rooted.open_regular_blocking(&relative("file")).unwrap();

        std::fs::rename(&path, root.path().join("old-file")).unwrap();
        std::fs::write(&path, b"replacement source").unwrap();
        xattr::set(&path, "user.sy-source", b"replacement").unwrap();

        assert_eq!(
            user_xattrs(
                rooted
                    .read_open_file_xattrs_blocking(&opened, &relative("file"))
                    .unwrap()
            ),
            vec![(OsString::from("user.sy-source"), b"scanned".to_vec())]
        );
    }

    #[tokio::test]
    async fn rooted_xattrs_refuse_parent_escape_and_symlink_leaf() {
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::write(outside.path().join("file"), b"outside").unwrap();
        std::fs::write(root.path().join("real"), b"real").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("file"), root.path().join("leaf")).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let name = OsString::from("user.sy-test");
        // Match the escaped inode so identity rejection cannot mask a broken
        // no-follow boundary in either the ancestor or leaf case.
        let outside_identity = crate::endpoint::local_identity::metadata_identity(
            &std::fs::metadata(outside.path().join("file")).unwrap(),
            EntryKind::File,
        )
        .unwrap();

        assert!(rooted
            .read_observed_xattrs_blocking(
                &relative("escape/file"),
                EntryKind::File,
                outside_identity
            )
            .is_err());
        assert!(rooted
            .read_observed_xattrs_blocking(&relative("leaf"), EntryKind::File, outside_identity)
            .is_err());
        assert!(rooted
            .write_xattrs_blocking(
                &relative("escape/file"),
                EntryKind::File,
                &[(name.clone(), b"escape".to_vec())],
            )
            .is_err());
        assert!(rooted
            .write_xattrs_blocking(
                &relative("leaf"),
                EntryKind::File,
                &[(name, b"escape".to_vec())],
            )
            .is_err());
        assert!(xattr::get(outside.path().join("file"), "user.sy-test")
            .unwrap()
            .is_none());
    }
    #[tokio::test]
    async fn dropped_stage_preserves_destination_and_removes_temp() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"old").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        {
            let mut staged = rooted
                .begin_staged_file_blocking(&relative("file"))
                .unwrap();
            staged.file_mut().write_all(b"new").unwrap();
        }

        assert_eq!(std::fs::read(root.path().join("file")).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn staged_file_refuses_parent_symlink_escape() {
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        assert!(rooted
            .begin_staged_file_blocking(&relative("escape/file"))
            .is_err());
        assert!(!outside.path().join("file").exists());
    }

    #[tokio::test]
    async fn confined_directory_create_refuses_parent_symlink_escape() {
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        assert!(rooted
            .create_directory_blocking(&relative("escape/new-dir"))
            .is_err());
        assert!(!outside.path().join("new-dir").exists());
    }

    #[tokio::test]
    async fn confined_symlink_replace_is_atomic_and_preserves_target_bytes() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("entry"), b"old").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        rooted
            .replace_symlink_blocking(
                &relative("entry"),
                Path::new("../target"),
                ExpectedDestination::SnapshotAtOpen,
                None,
            )
            .unwrap();
        let metadata = std::fs::symlink_metadata(root.path().join("entry")).unwrap();
        assert!(metadata.file_type().is_symlink());
        assert_eq!(
            std::fs::read_link(root.path().join("entry")).unwrap(),
            Path::new("../target")
        );
    }

    #[tokio::test]
    async fn confined_remove_never_follows_parent_symlink() {
        let root = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::write(outside.path().join("keep"), b"outside").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        assert!(rooted
            .remove_destination_blocking(&relative("escape/keep"), false, None)
            .is_err());
        assert_eq!(
            std::fs::read(outside.path().join("keep")).unwrap(),
            b"outside"
        );
    }

    #[tokio::test]
    async fn confined_remove_handles_filelike_and_directory_leaves() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"data").unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        rooted
            .remove_destination_blocking(&relative("file"), false, None)
            .unwrap();
        rooted
            .remove_destination_blocking(&relative("dir"), true, None)
            .unwrap();
        assert!(!root.path().join("file").exists());
        assert!(!root.path().join("dir").exists());
        std::fs::create_dir(root.path().join("protected")).unwrap();
        std::fs::write(root.path().join("protected/child"), b"keep").unwrap();
        rooted
            .remove_destination_blocking(&relative("protected"), true, None)
            .unwrap();
        assert_eq!(
            std::fs::read(root.path().join("protected/child")).unwrap(),
            b"keep"
        );
    }

    #[tokio::test]
    async fn confined_remove_validates_destination_identity() {
        let root = tempfile::TempDir::new().unwrap();
        let file_path = root.path().join("file");
        let dir_path = root.path().join("dir");
        std::fs::write(&file_path, b"initial content").unwrap();
        std::fs::create_dir(&dir_path).unwrap();

        let file_meta = std::fs::symlink_metadata(&file_path).unwrap();
        let file_id =
            crate::endpoint::local_identity::metadata_identity(&file_meta, EntryKind::File)
                .unwrap();

        let dir_meta = std::fs::symlink_metadata(&dir_path).unwrap();
        let dir_id =
            crate::endpoint::local_identity::metadata_identity(&dir_meta, EntryKind::Directory)
                .unwrap();

        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        // Vanished entry is idempotent success.
        rooted
            .remove_destination_blocking(&relative("nonexistent"), false, Some(file_id))
            .unwrap();

        // Mismatched file identity fails and preserves the file.
        let wrong_id = EntryIdentity::from_bytes([99; 32]);
        let err = rooted
            .remove_destination_blocking(&relative("file"), false, Some(wrong_id))
            .unwrap_err();
        assert!(matches!(err, RootedFsError::DestinationChanged(_)));
        assert!(file_path.exists());

        // Type mismatch (file requested as directory) fails.
        let err = rooted
            .remove_destination_blocking(&relative("file"), true, None)
            .unwrap_err();
        assert!(matches!(err, RootedFsError::DestinationChanged(_)));
        assert!(file_path.exists());

        // Matching file identity succeeds.
        rooted
            .remove_destination_blocking(&relative("file"), false, Some(file_id))
            .unwrap();
        assert!(!file_path.exists());

        // Mismatched directory identity fails and preserves the dir.
        let err = rooted
            .remove_destination_blocking(&relative("dir"), true, Some(wrong_id))
            .unwrap_err();
        assert!(matches!(err, RootedFsError::DestinationChanged(_)));
        assert!(dir_path.exists());

        // Matching directory identity succeeds.
        rooted
            .remove_destination_blocking(&relative("dir"), true, Some(dir_id))
            .unwrap();
        assert!(!dir_path.exists());
    }

    #[tokio::test]
    async fn root_descriptor_remains_pinned_after_path_swap() {
        let parent = tempfile::TempDir::new().unwrap();
        let root_path = parent.path().join("root");
        let moved_path = parent.path().join("moved");
        let outside = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(&root_path).unwrap();
        std::fs::write(root_path.join("file"), b"pinned").unwrap();
        std::fs::write(outside.path().join("file"), b"outside").unwrap();

        let rooted = RootedFs::open(root_path.clone()).await.unwrap();
        std::fs::rename(&root_path, &moved_path).unwrap();
        std::os::unix::fs::symlink(outside.path(), &root_path).unwrap();

        let mut file = rooted.open_regular_blocking(&relative("file")).unwrap();
        let mut contents = String::new();
        file.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "pinned");

        let mut staged = rooted
            .begin_staged_file_blocking(&relative("file"))
            .unwrap();
        staged.file_mut().write_all(b"committed").unwrap();
        staged.commit().unwrap();
        assert_eq!(
            std::fs::read(moved_path.join("file")).unwrap(),
            b"committed"
        );
        assert_eq!(
            std::fs::read(outside.path().join("file")).unwrap(),
            b"outside"
        );
    }

    #[tokio::test]
    async fn staged_symlink_rejects_racing_create_and_update_destinations() {
        for update in [false, true] {
            for directory in [false, true] {
                let root = tempfile::TempDir::new().unwrap();
                let dest = root.path().join("target");
                let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
                let expected = if update {
                    std::os::unix::fs::symlink("old", &dest).unwrap();
                    let (_, identity) = rooted
                        .path_identity_blocking(&relative("target"))
                        .unwrap()
                        .unwrap();
                    ExpectedDestination::Unchanged(identity)
                } else {
                    ExpectedDestination::Absent
                };
                let staged = rooted
                    .begin_staged_symlink_blocking(
                        &relative("target"),
                        Path::new("new"),
                        expected,
                        None,
                    )
                    .unwrap();
                if update {
                    std::fs::remove_file(&dest).unwrap();
                }
                if directory {
                    std::fs::create_dir(&dest).unwrap();
                    std::fs::write(dest.join("child"), b"raced").unwrap();
                } else {
                    std::fs::write(&dest, b"raced").unwrap();
                }
                assert!(matches!(
                    staged.commit(),
                    Err(RootedFsError::DestinationChanged(_))
                ));
                let retained = if directory { dest.join("child") } else { dest };
                assert_eq!(std::fs::read(retained).unwrap(), b"raced");
                assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
            }
        }
    }

    #[tokio::test]
    async fn symlink_mtime_is_applied_behind_private_staging_before_publication() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let root = tempfile::TempDir::new().unwrap();
        std::os::unix::fs::symlink("old", root.path().join("target")).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let modified = Timestamp::new(1_600_000_000, 123_456_789).unwrap();
        let staged = rooted
            .begin_staged_symlink_blocking(
                &relative("target"),
                Path::new("new"),
                ExpectedDestination::SnapshotAtOpen,
                Some(modified),
            )
            .unwrap();
        let private = root.path().join(&staged.staging_dir_name);
        assert_eq!(
            std::fs::metadata(&private).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let metadata = std::fs::symlink_metadata(private.join(&staged.temp_name)).unwrap();
        assert_eq!(metadata.mtime(), modified.seconds());
        assert_eq!(metadata.mtime_nsec(), i64::from(modified.nanoseconds()));
        assert_eq!(
            std::fs::read_link(root.path().join("target")).unwrap(),
            Path::new("old")
        );
        staged.commit().unwrap();
        let metadata = std::fs::symlink_metadata(root.path().join("target")).unwrap();
        assert_eq!(metadata.mtime(), modified.seconds());
        assert_eq!(metadata.mtime_nsec(), i64::from(modified.nanoseconds()));
        assert!(!private.exists());
    }

    #[tokio::test]
    async fn directory_gaining_child_before_commit_survives_file_and_symlink_replacement() {
        for symlink in [false, true] {
            let root = tempfile::TempDir::new().unwrap();
            let dest = root.path().join("target");
            std::fs::create_dir(&dest).unwrap();
            let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
            let (_, identity) = rooted
                .path_identity_blocking(&relative("target"))
                .unwrap()
                .unwrap();
            let expected = ExpectedDestination::Unchanged(identity);
            let staged = if symlink {
                rooted
                    .begin_staged_symlink_blocking(
                        &relative("target"),
                        Path::new("new"),
                        expected,
                        None,
                    )
                    .unwrap()
            } else {
                rooted
                    .begin_staged_file_with_expectation_blocking(&relative("target"), expected)
                    .unwrap()
                    .namespace
            };
            std::fs::write(dest.join("child"), b"keep").unwrap();
            assert!(matches!(
                staged.commit(),
                Err(RootedFsError::NonEmptyDirectoryReplacement(_))
            ));
            assert_eq!(std::fs::read(dest.join("child")).unwrap(), b"keep");
            assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        }
    }

    #[tokio::test]
    async fn exchange_cleanup_retains_raced_in_children_and_reports_committed_failure() {
        for symlink in [false, true] {
            let root = tempfile::TempDir::new().unwrap();
            let dest = root.path().join("target");
            std::fs::create_dir(&dest).unwrap();
            let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
            let (_, identity) = rooted
                .path_identity_blocking(&relative("target"))
                .unwrap()
                .unwrap();
            let expected = ExpectedDestination::Unchanged(identity);
            let mut staged = if symlink {
                rooted
                    .begin_staged_symlink_blocking(
                        &relative("target"),
                        Path::new("new"),
                        expected,
                        None,
                    )
                    .unwrap()
            } else {
                rooted
                    .begin_staged_file_with_expectation_blocking(&relative("target"), expected)
                    .unwrap()
                    .namespace
            };
            let private = root.path().join(&staged.staging_dir_name);
            let old = private.join(&staged.temp_name);
            let held_directory =
                open_dir_at(staged.parent_fd.as_raw_fd(), &staged.destination_name).unwrap();
            staged.seal_staging().unwrap();
            let mut lineage = rooted.retirement.lock().unwrap();
            staged
                .publish_blocking(None, None, None, Some(&mut lineage), || Ok(()))
                .unwrap();
            // A writer can keep using its old directory FD after exchange.
            let mut child =
                create_staging_file_at(held_directory.as_raw_fd(), OsStr::new("child")).unwrap();
            child.write_all(b"keep").unwrap();
            assert!(matches!(
                staged.finish_commit_blocking(Some(&mut lineage)),
                Err(RootedFsError::CommittedCleanupPending { .. })
            ));
            drop(staged);
            assert_eq!(std::fs::read(old.join("child")).unwrap(), b"keep");
            let metadata = std::fs::symlink_metadata(&dest).unwrap();
            assert_eq!(metadata.file_type().is_symlink(), symlink);
            assert_eq!(metadata.is_file(), !symlink);
        }
    }

    #[tokio::test]
    async fn staged_file_replaces_empty_directory() {
        let root = tempfile::TempDir::new().unwrap();
        let dir_path = root.path().join("target");
        std::fs::create_dir(&dir_path).unwrap();

        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let mut staged = rooted
            .begin_staged_file_blocking(&relative("target"))
            .unwrap();
        staged.file_mut().write_all(b"new file content").unwrap();
        staged.commit().unwrap();

        let meta = std::fs::symlink_metadata(&dir_path).unwrap();
        assert!(meta.is_file());
        assert_eq!(std::fs::read(&dir_path).unwrap(), b"new file content");
    }

    #[tokio::test]
    async fn symlink_replaces_empty_directory() {
        let root = tempfile::TempDir::new().unwrap();
        let dir_path = root.path().join("target");
        std::fs::create_dir(&dir_path).unwrap();

        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        rooted
            .replace_symlink_blocking(
                &relative("target"),
                Path::new("somewhere/else"),
                ExpectedDestination::SnapshotAtOpen,
                None,
            )
            .unwrap();

        let meta = std::fs::symlink_metadata(&dir_path).unwrap();
        assert!(meta.file_type().is_symlink());
        assert_eq!(
            std::fs::read_link(&dir_path).unwrap(),
            PathBuf::from("somewhere/else")
        );
    }
}
