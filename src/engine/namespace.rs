//! Destination namespace semantics and bounded alias preflight.
//!
//! A case-insensitive or normalization-insensitive destination can collapse two
//! distinct selected names onto one entry, silently replacing user data.
//! Preflight therefore checks every planned and kept name — plus its ancestor
//! prefixes — for aliasing before any destination mutation.
//!
//! Two bounds matter:
//!
//! - **Memory.** A tree (or one directory) can be arbitrarily wide, so the
//!   detector spools sorted runs to owned temporary files and merges with
//!   bounded fan-in instead of retaining a whole-tree map. Inactive runs own
//!   only scratch paths, not descriptors.
//! - **Honesty.** Filesystem name rules are not fully knowable from an OS name
//!   or a Unicode transform. `NamespaceSemantics` records what each containing
//!   directory actually folds; when a rule is unknown the check stays conservative
//!   (assumes folding) and reports `NamespaceAmbiguity` instead of claiming a
//!   definitive collision. Known folding axes still do not qualify a native
//!   Unicode table/version: generic Unicode matches remain ambiguity too.

use super::domain::RelativePath;
use super::native_path;
use caseless::Caseless;
use futures::future::BoxFuture;
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io;
use tokio::io::AsyncWriteExt;
use unicode_normalization::UnicodeNormalization;

/// How one name-comparison axis behaves on the destination filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Folding {
    /// The axis preserves distinctions: only byte-identical names alias.
    Exact,
    /// The axis folds names (case folding and/or Unicode canonical
    /// decomposition), so distinct byte names can alias.
    Folded,
    /// The axis could not be determined for this containing directory.
    ///
    /// Preflight treats an unknown axis as folding (the conservative
    /// direction) and reports detected aliases as ambiguity rather than as a
    /// proven collision.
    Unspecified,
}

/// Name-comparison semantics of one containing destination directory.
///
/// These describe the destination filesystem, not the endpoint OS: APFS can be
/// case-sensitive, ext4 directories can opt into case folding, and removable
/// FAT/exFAT volumes fold case on any OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NamespaceSemantics {
    pub case: Folding,
    pub normalization: Folding,
}

impl Default for NamespaceSemantics {
    fn default() -> Self {
        Self::UNSPECIFIED
    }
}

impl NamespaceSemantics {
    /// Names are proven byte-exact for the observed directory.
    pub const BYTE_EXACT: Self = Self {
        case: Folding::Exact,
        normalization: Folding::Exact,
    };

    /// Nothing is known about the directory; assume folding and stay conservative.
    pub const UNSPECIFIED: Self = Self {
        case: Folding::Unspecified,
        normalization: Folding::Unspecified,
    };

    /// Case folding with Unicode canonical decomposition.
    pub const CASE_AND_NORMALIZATION_FOLDED: Self = Self {
        case: Folding::Folded,
        normalization: Folding::Folded,
    };

    /// True when distinct child names cannot alias in this directory only.
    pub const fn is_byte_exact(self) -> bool {
        matches!(self.case, Folding::Exact) && matches!(self.normalization, Folding::Exact)
    }

    const fn folds_case(self, lenient: bool) -> bool {
        match self.case {
            Folding::Exact => false,
            Folding::Folded => true,
            Folding::Unspecified => lenient,
        }
    }

    const fn folds_normalization(self, lenient: bool) -> bool {
        match self.normalization {
            Folding::Exact => false,
            Folding::Folded => true,
            Folding::Unspecified => lenient,
        }
    }

    /// Alias key for one child name, never its containing directory.
    ///
    /// `lenient` folds every axis that is `Folded` *or* `Unspecified`. The
    /// strict form transforms only ASCII names under proven-folded axes.
    /// Non-ASCII transformations have no qualified native Unicode profile, so
    /// their matches are ambiguity, not proof of filesystem equivalence.
    fn append_key(self, bytes: &mut Vec<u8>, child: &OsStr, lenient: bool) {
        #[cfg(unix)]
        if child.as_encoded_bytes().is_ascii() {
            fold_component(bytes, child, self.folds_case(lenient), false);
            return;
        }
        // Native folding capabilities do not specify a Unicode table/version
        // or every filesystem collation detail. Only ASCII transformations
        // can establish a strict key; Unicode matches remain conservative.
        if !lenient && !child.as_encoded_bytes().is_ascii() {
            bytes.extend_from_slice(&native_path::encode(child));
            return;
        }
        let fold_case = self.folds_case(lenient);
        let fold_norm = self.folds_normalization(lenient);
        if !fold_case && !fold_norm {
            bytes.extend_from_slice(&native_path::encode(child));
            return;
        }

        fold_component(bytes, child, fold_case, fold_norm);
    }
}

/// The directory whose native rules govern a child name. Root is an explicit
/// empty parent, not an invalid/empty `RelativePath`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum NamespaceParent {
    Root,
    Directory(RelativePath),
}

/// One native lookup result. It must still join an original destination
/// observation; this is not permission to mutate the looked-up name.
pub struct SpellingLookup {
    pub observed: RelativePath,
    pub identity: super::domain::EntryIdentity,
}

/// Run-owned qualification of original containing-directory observations.
///
/// The backend retains observation authority; a fresh stat cannot substitute for
/// that authority. `seal` validates the completed qualification set, but does not
/// establish collision proof or turn an incomplete scan into an admitted plan.
pub trait NamespaceQualification: Send + Sync {
    /// Whether this run accepts original profiles carried by the OLD scan.
    #[doc(hidden)]
    fn wants_scan_profiles(&self) -> bool {
        false
    }

    #[doc(hidden)]
    fn wants_scan_profile_batches(&self) -> bool {
        false
    }

    #[doc(hidden)]
    fn seed_scan_profiles(
        &self,
        _directories: Vec<RelativePath>,
        _profiles: Vec<crate::protocol::WireParentProfile>,
    ) -> Result<()> {
        Err(io::Error::other("scan profiles were not negotiated").into())
    }

    /// Whether discovery should collect literal OLD containing parents.
    fn wants_scanned_parents(&self) -> bool {
        false
    }

    /// Optional cache warm-up between completed discovery and reconciliation.
    fn prime_scanned_parents<'a>(
        &'a self,
        _parents: BTreeSet<RelativePath>,
        _stop: &'a super::controller::PreflightStop,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Whether a completed empty destination scan can use initial-copy batching.
    fn wants_new_parents(&self) -> bool {
        false
    }

    fn prime_new_parents<'a>(
        &'a self,
        _parents: BTreeSet<RelativePath>,
        _stop: &'a super::controller::PreflightStop,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Capture a predicted absence; an existing directory is a refusal.
    #[doc(hidden)]
    fn wire_qualify_new_parent(
        &self,
        _parent: &RelativePath,
    ) -> BoxFuture<'_, Result<crate::protocol::WireParentProfile>> {
        Box::pin(async { Err(io::Error::other("new parent qualification unavailable").into()) })
    }

    /// Reverify an original observed directory, never capture a new binding.
    #[doc(hidden)]
    fn wire_qualify_observed_parent(
        &self,
        _parent: &RelativePath,
    ) -> BoxFuture<'_, Result<crate::protocol::WireParentProfile>> {
        Box::pin(async {
            Err(io::Error::other("observed parent qualification unavailable").into())
        })
    }

    /// Whether this backend can check native looked-up slots against a literal tree scan.
    fn checks_tree_spelling(&self) -> bool {
        false
    }

    /// The number of independent, ordered alias lookups the planner may keep
    /// in flight. Connected destinations pipeline RPCs; native lookups keep
    /// one blocking worker at a time.
    fn spelling_lookup_window(&self) -> std::num::NonZeroUsize {
        std::num::NonZeroUsize::MIN
    }

    /// No-follow lookup in an originally observed parent. A returned identity is
    /// only a join candidate; the held-parent spelling proof is still required.
    fn lookup_tree_spelling<'a>(
        &'a self,
        _path: &'a RelativePath,
    ) -> BoxFuture<'a, Result<Option<SpellingLookup>>> {
        Box::pin(async { Ok(None) })
    }

    fn prove_tree_spelling<'a>(
        &'a self,
        _old: &'a RelativePath,
        _desired: &'a RelativePath,
        _expected: super::domain::EntryIdentity,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Err(io::Error::other("native spelling proof unavailable").into()) })
    }

    /// Planning hint only; native seal still verifies every original binding.
    fn uniform_semantics(&self) -> Option<NamespaceSemantics> {
        None
    }
    #[doc(hidden)]
    fn uniform_wire_mount(&self) -> Option<crate::protocol::WireMountCapabilities> {
        None
    }

    #[doc(hidden)]
    fn wire_mount(
        &self,
        _parent: NamespaceParent,
    ) -> BoxFuture<'_, Result<crate::protocol::WireMountCapabilities>> {
        Box::pin(async {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "destination mount profile unavailable",
            )
            .into())
        })
    }

    fn qualify<'a>(&'a self, parent: NamespaceParent) -> BoxFuture<'a, Result<NamespaceSemantics>>;
    fn destination_mtime<'a>(
        &'a self,
        _path: &'a RelativePath,
    ) -> BoxFuture<'a, Result<super::planner::DestinationMtime>> {
        Box::pin(async { Ok(super::planner::DestinationMtime::default()) })
    }

    /// Validate an operation that will publish a name or set metadata.
    fn qualify_output<'a>(
        &'a self,
        _path: &'a RelativePath,
        _kind: crate::engine::domain::EntryKind,
        _size: u64,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Check the held ancestor for a planned pathless copied-root creation.
    /// This does nothing for a present root or a contents-only operand.
    fn qualify_copied_root_create(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Check whether the destination parent permits creating or removing names.
    fn qualify_namespace_write<'a>(&'a self, _path: &'a RelativePath) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Batch form of `qualify_namespace_write`. The default checks each
    /// path in order; implementations may coalesce the blocking work.
    fn qualify_namespace_writes<'a>(
        &'a self,
        paths: &'a [RelativePath],
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            for path in paths {
                self.qualify_namespace_write(path).await?;
            }
            Ok(())
        })
    }

    fn qualify_directory_replacement<'a>(
        &'a self,
        _path: &'a RelativePath,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Bound the synthesized copy for a deletion backup before mutations.
    fn validate_delete_backup<'a>(
        &'a self,
        _output: &'a RelativePath,
        _main: &'a dyn NamespaceQualification,
        _input: &'a super::delete_plan::DeleteAction,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn backup_input_size<'a>(
        &'a self,
        _input: &'a super::delete_plan::DeleteAction,
    ) -> BoxFuture<'a, Result<u64>> {
        Box::pin(async {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "cannot qualify the size of the backup input",
            )
            .into())
        })
    }

    /// Prove that native lookup of a derived backup does not reach an unscanned
    /// differently spelled name, including its original in-root ancestors.
    fn validate_backup_address<'a>(&'a self, path: RelativePath) -> BoxFuture<'a, Result<()>>;
    fn seal(&self) -> BoxFuture<'_, Result<()>>;
}

/// Bounded collection of non-root containing directories from emitted OLD
/// entries. Overflow abandons the optimization for the entire run.
#[derive(Default)]
pub struct ScannedParents {
    paths: Option<BTreeSet<RelativePath>>,
    bytes: usize,
}

const MAX_SCANNED_PARENTS: usize = 4096;
const MAX_SCANNED_PARENT_BYTES: usize = 1024 * 1024;

impl ScannedParents {
    pub fn new(qualification: &dyn NamespaceQualification) -> Self {
        Self {
            paths: qualification.wants_scanned_parents().then(BTreeSet::new),
            bytes: 0,
        }
    }

    pub fn observe(&mut self, path: &RelativePath) {
        if self.paths.is_some() {
            if let Some(parent) = path.parent() {
                self.insert(parent);
            }
        }
    }

    pub(crate) fn collecting() -> Self {
        Self {
            paths: Some(BTreeSet::new()),
            bytes: 0,
        }
    }

    pub(crate) fn observe_source_directory(&mut self, entry: &super::domain::Entry) {
        if self.paths.is_some() && entry.is_directory() && !entry.is_protected() {
            self.insert(entry.path.clone());
        }
    }

    pub(super) fn insert(&mut self, parent: RelativePath) {
        let Some(paths) = &mut self.paths else { return };
        if paths.contains(&parent) {
            return;
        }
        let bytes = self.bytes + parent.as_path().as_os_str().as_encoded_bytes().len();
        if paths.len() == MAX_SCANNED_PARENTS || bytes > MAX_SCANNED_PARENT_BYTES {
            self.paths = None;
        } else {
            paths.insert(parent);
            self.bytes = bytes;
        }
    }

    pub(super) fn into_paths(self) -> Option<BTreeSet<RelativePath>> {
        self.paths.filter(|paths| !paths.is_empty())
    }
}

/// Complete effect declarations for MAIN and the one optional BACKUP root.
pub struct NamespacePreflight<'a> {
    pub destination: &'a dyn NamespaceQualification,
    pub backup: Option<BackupNamespace<'a>>,
    pub(super) tree_spelling: Option<bool>,
    pub(super) legacy_spelling_peer: bool,
    pub(super) scanned_parents: ScannedParents,
    pub(super) prime_new_parents: bool,
}
impl<'a> NamespacePreflight<'a> {
    pub fn new(destination: &'a dyn NamespaceQualification) -> Self {
        Self {
            destination,
            backup: None,
            tree_spelling: None,
            legacy_spelling_peer: false,
            scanned_parents: ScannedParents::default(),
            prime_new_parents: false,
        }
    }
    pub fn with_scanned_parents(mut self, parents: ScannedParents) -> Self {
        self.scanned_parents = parents;
        self
    }
    /// Only for an empty OLD tree scan and ordinary SOURCE directory selection.
    /// The native destination still qualifies each predicted absence.
    pub fn with_new_parent_batch(mut self, eligible: bool) -> Self {
        self.prime_new_parents = eligible;
        self
    }
    /// Detect spelling aliases for this endpoint pair. When mutation is
    /// incompatible with the requested policy, retain the normal preflight
    /// refusal for any alias requiring a change.
    pub fn with_tree_spelling(mut self, allow: bool) -> Self {
        self.tree_spelling = Some(allow);
        self
    }
    /// The older peer cannot provide all observations needed to protect
    /// differently spelled OLD slots. Only exact-name parents can delete.
    pub fn with_legacy_spelling_peer(mut self, legacy: bool) -> Self {
        self.legacy_spelling_peer = legacy;
        self
    }
    pub fn with_backup(mut self, backup: BackupNamespace<'a>) -> Self {
        self.backup = Some(backup);
        self
    }
}
pub struct BackupNamespace<'a> {
    pub policy: &'a super::backup::BackupPolicy,
    /// Same native run owner, with explicit backup-purpose routing on SSH.
    pub qualification: &'a dyn NamespaceQualification,
    pub external: Option<&'a crate::rooted_fs::backup::BackupRoot>,
    /// Hardlink topology repair may publish an otherwise unchanged member.
    pub potential_hardlinks: bool,
}

#[cfg(test)]
pub(crate) struct FixedNamespaceQualification(pub NamespaceSemantics);

#[cfg(test)]
impl NamespaceQualification for FixedNamespaceQualification {
    fn qualify<'a>(
        &'a self,
        _parent: NamespaceParent,
    ) -> BoxFuture<'a, Result<NamespaceSemantics>> {
        Box::pin(async { Ok(self.0) })
    }

    fn validate_backup_address(&self, _path: RelativePath) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn seal(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

fn fold_component(
    bytes: &mut Vec<u8>,
    component: &std::ffi::OsStr,
    fold_case: bool,
    fold_norm: bool,
) {
    let raw = component.as_encoded_bytes();
    // ASCII has no normalization work or multi-character fold expansions.
    if raw.is_ascii() {
        bytes.extend(raw.iter().map(|&byte| {
            if fold_case {
                byte.to_ascii_lowercase()
            } else {
                byte
            }
        }));
        return;
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        // Non-UTF-8 names have no Unicode folding model; fold ASCII case only.
        for &byte in raw {
            bytes.push(if fold_case {
                byte.to_ascii_lowercase()
            } else {
                byte
            });
        }
        return;
    };

    match (fold_case, fold_norm) {
        // Canonical caseless matching requires decomposition both before and
        // after full folding. Lowercasing alone misses expansions (ß -> ss),
        // ligatures and equivalences such as the two lowercase Greek sigmas.
        (true, true) => append_chars(bytes, text.nfd().default_case_fold().nfd()),
        (true, false) => append_chars(bytes, text.chars().default_case_fold()),
        (false, true) => append_chars(bytes, text.nfd()),
        (false, false) => bytes.extend_from_slice(raw),
    }
}

fn append_chars(bytes: &mut Vec<u8>, chars: impl Iterator<Item = char>) {
    for ch in chars {
        let mut buffer = [0_u8; 4];
        bytes.extend_from_slice(ch.encode_utf8(&mut buffer).as_bytes());
    }
}

impl From<crate::protocol::WireNamespaceSemantics> for NamespaceSemantics {
    fn from(wire: crate::protocol::WireNamespaceSemantics) -> Self {
        use crate::protocol::NameFolding as WireFolding;

        fn folding(value: WireFolding) -> Folding {
            match value {
                WireFolding::Exact => Folding::Exact,
                WireFolding::Folded => Folding::Folded,
                WireFolding::Unspecified => Folding::Unspecified,
            }
        }

        Self {
            case: folding(wire.case),
            normalization: folding(wire.normalization),
        }
    }
}

impl From<NamespaceSemantics> for crate::protocol::WireNamespaceSemantics {
    fn from(semantics: NamespaceSemantics) -> Self {
        use crate::protocol::NameFolding as WireFolding;

        fn folding(value: Folding) -> WireFolding {
            match value {
                Folding::Exact => WireFolding::Exact,
                Folding::Folded => WireFolding::Folded,
                Folding::Unspecified => WireFolding::Unspecified,
            }
        }

        Self {
            case: folding(semantics.case),
            normalization: folding(semantics.normalization),
        }
    }
}

/// Destination names alias: one entry would silently replace the other.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "destination namespace collision: '{colliding}' collides with '{existing}' under case-insensitive/normalizing semantics"
)]
pub struct NamespaceCollision {
    pub existing: RelativePath,
    pub colliding: RelativePath,
}

/// Destination names may alias because name semantics are unknown.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "destination namespace ambiguity: '{colliding}' may collide with '{existing}'; destination name semantics could not be determined"
)]
pub struct NamespaceAmbiguity {
    pub existing: RelativePath,
    pub colliding: RelativePath,
}

#[derive(Debug, thiserror::Error)]
pub enum NamespacePreflightError {
    #[error(transparent)]
    Collision(#[from] NamespaceCollision),

    #[error(transparent)]
    Ambiguity(#[from] NamespaceAmbiguity),

    #[error("backup output '{0}' overlaps a source-backed destination")]
    BackupOverlapsDestination(RelativePath),

    #[error("native byte collation is unqualified for non-UTF-8 destination name: {0}")]
    UnqualifiedByteCollation(RelativePath),

    #[error("namespace preflight I/O failed: {0}")]
    Io(#[from] io::Error),

    #[error("namespace preflight scratch worker failed: {0}")]
    Worker(String),

    #[error("namespace preflight record is too large: {actual} bytes, maximum {maximum}")]
    RecordTooLarge { actual: usize, maximum: usize },

    #[error("namespace preflight scratch record is invalid: {0}")]
    InvalidRecord(&'static str),
}

pub type Result<T> = std::result::Result<T, NamespacePreflightError>;

const MAX_RECORD_BYTES: usize = 1024 * 1024;

/// Resource bounds for the disk-backed alias sort.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpillBudget {
    /// Encoded record bytes before an in-memory run is sorted and spilled.
    /// Checked after each record, so overshoot is at most `MAX_RECORD_BYTES`,
    /// not the sum of all ancestors of a path.
    pub run_bytes: usize,
    /// Maximum simultaneously open input runs; a merge also owns one output
    /// descriptor (unless it is the final, check-only merge).
    pub merge_fan_in: usize,
}

impl Default for SpillBudget {
    fn default() -> Self {
        Self {
            run_bytes: 4 * 1024 * 1024,
            merge_fan_in: 8,
        }
    }
}

/// One alias-check record: parent-scoped keys and the full native diagnostic path.
/// Both keys start with an exact, length-tagged containing-parent spelling.
/// Ancestor aliases are checked as children in their own containing directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
enum RecordRole {
    Name,
    Source,
    Backup,
}

// Disjoint from the normal key's length-tagged parent prefix.
const EXACT_CLAIM_LANE: [u8; 4] = u32::MAX.to_be_bytes();

#[derive(Debug, Clone)]
struct SortRecord {
    lenient_key: Vec<u8>,
    strict_key: Option<Vec<u8>>,
    path: Vec<u8>,
    role: RecordRole,
}

impl SortRecord {
    fn new(semantics: NamespaceSemantics, path: &RelativePath) -> Result<Self> {
        let parent = path
            .as_path()
            .parent()
            .ok_or(NamespacePreflightError::InvalidRecord(
                "relative path has no containing parent",
            ))?;
        Self::with_parent(semantics, path, &native_path::encode(parent.as_os_str()))
    }

    fn with_parent(
        semantics: NamespaceSemantics,
        path: &RelativePath,
        parent_bytes: &[u8],
    ) -> Result<Self> {
        let native = path.as_path();
        let child = native
            .file_name()
            .ok_or(NamespacePreflightError::InvalidRecord(
                "relative path has no child name",
            ))?;
        // Unknown collation may fold non-UTF-8 bytes (for example XFS ascii-ci
        // folds Latin-1 C0/E0). ASCII folding is not a safe substitute.
        if semantics.case == Folding::Unspecified && child.to_str().is_none() {
            return Err(NamespacePreflightError::UnqualifiedByteCollation(
                path.clone(),
            ));
        }
        if parent_bytes.len() > MAX_RECORD_BYTES {
            return Err(NamespacePreflightError::RecordTooLarge {
                actual: parent_bytes.len(),
                maximum: MAX_RECORD_BYTES,
            });
        }
        let scoped_key = |lenient| {
            let mut key =
                Vec::with_capacity(4 + parent_bytes.len() + child.as_encoded_bytes().len());
            key.extend_from_slice(&(parent_bytes.len() as u32).to_be_bytes());
            key.extend_from_slice(parent_bytes);
            semantics.append_key(&mut key, child, lenient);
            key
        };
        let lenient_key = scoped_key(true);
        // ASCII normalization is already NFD. An unknown case axis matters
        // only when there are uppercase ASCII bytes to fold.
        let identical_ascii = cfg!(unix)
            && child.as_encoded_bytes().is_ascii()
            && (semantics.case != Folding::Unspecified
                || !child.as_encoded_bytes().iter().any(u8::is_ascii_uppercase));
        let strict_key = if identical_ascii {
            None
        } else {
            let strict = scoped_key(false);
            (strict != lenient_key).then_some(strict)
        };
        let record = Self {
            lenient_key,
            strict_key,
            path: native_path::encode(native.as_os_str()),
            role: RecordRole::Name,
        };
        let size = record.encoded_len();
        if size > MAX_RECORD_BYTES {
            return Err(NamespacePreflightError::RecordTooLarge {
                actual: size,
                maximum: MAX_RECORD_BYTES,
            });
        }
        Ok(record)
    }

    fn claim(path: &RelativePath, role: RecordRole) -> Result<Self> {
        debug_assert_ne!(role, RecordRole::Name);
        let canonical: std::path::PathBuf = path.as_path().components().collect();
        let path = native_path::encode(canonical.as_os_str());
        let mut lenient_key = EXACT_CLAIM_LANE.to_vec();
        lenient_key.extend_from_slice(&path);
        let record = Self {
            lenient_key,
            strict_key: None,
            path,
            role,
        };
        let size = record.encoded_len();
        if size > MAX_RECORD_BYTES {
            return Err(NamespacePreflightError::RecordTooLarge {
                actual: size,
                maximum: MAX_RECORD_BYTES,
            });
        }
        Ok(record)
    }

    fn duplicate_of(&self, previous: &Self) -> Result<bool> {
        if self.path != previous.path {
            return Ok(false);
        }
        if self.role != previous.role {
            return Err(NamespacePreflightError::BackupOverlapsDestination(
                self.relative_path()?,
            ));
        }
        Ok(true)
    }

    fn encoded_len(&self) -> usize {
        self.lenient_key.len() + self.strict_key.as_ref().map_or(0, Vec::len) + self.path.len() + 13
    }

    fn encode(&self, out: &mut Vec<u8>) {
        // A zero-length strict field means identical; scoped keys have >=4 bytes.
        for field in [
            self.lenient_key.as_slice(),
            self.strict_key.as_deref().unwrap_or_default(),
            self.path.as_slice(),
        ] {
            out.extend_from_slice(&(field.len() as u32).to_be_bytes());
            out.extend_from_slice(field);
        }
        out.push(self.role as u8);
    }

    fn same_strict_key(&self, other: &Self) -> bool {
        (self.strict_key.is_none() && other.strict_key.is_none())
            || self.strict_key() == other.strict_key()
    }

    fn strict_key(&self) -> &[u8] {
        self.strict_key.as_deref().unwrap_or(&self.lenient_key)
    }

    fn relative_path(&self) -> Result<RelativePath> {
        let path = native_path::decode(&self.path)?;
        RelativePath::new(path).map_err(|_| {
            NamespacePreflightError::InvalidRecord("scratch record holds an invalid relative path")
        })
    }
}

/// Sequential reader for scratch records with length validation before
/// allocation.
mod codec {
    use super::{NamespacePreflightError, Result, MAX_RECORD_BYTES};
    use tokio::io::AsyncReadExt;

    pub(super) struct RecordReader<'a> {
        file: &'a mut tokio::fs::File,
    }

    impl<'a> RecordReader<'a> {
        pub(super) fn new(file: &'a mut tokio::fs::File) -> Self {
            Self { file }
        }

        pub(super) async fn field(&mut self) -> Result<Vec<u8>> {
            let len = self.file.read_u32().await.map_err(map_truncated)? as usize;
            if len > MAX_RECORD_BYTES {
                return Err(NamespacePreflightError::InvalidRecord(
                    "record field exceeds maximum size",
                ));
            }
            let mut bytes = vec![0_u8; len];
            self.file
                .read_exact(&mut bytes)
                .await
                .map_err(map_truncated)?;
            Ok(bytes)
        }

        /// Read one record, returning `None` at a clean end of run.
        pub(super) async fn record(&mut self) -> Result<Option<super::SortRecord>> {
            // Probe four bytes for the first field length without consuming a
            // partial record: 0 bytes is a clean end, 1-3 is corruption.
            let mut probe = [0_u8; 4];
            let mut filled = 0;
            while filled < 4 {
                match self.file.read(&mut probe[filled..]).await {
                    Ok(0) if filled == 0 => return Ok(None),
                    Ok(0) => {
                        return Err(NamespacePreflightError::InvalidRecord(
                            "truncated record length",
                        ))
                    }
                    Ok(n) => filled += n,
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(NamespacePreflightError::Io(error)),
                }
            }
            let first_len = u32::from_be_bytes(probe) as usize;
            if first_len > MAX_RECORD_BYTES {
                return Err(NamespacePreflightError::InvalidRecord(
                    "record field exceeds maximum size",
                ));
            }
            let mut lenient_key = vec![0_u8; first_len];
            self.file
                .read_exact(&mut lenient_key)
                .await
                .map_err(map_truncated)?;
            let strict_key = self.field().await?;
            let path = self.field().await?;
            let role = match self.file.read_u8().await.map_err(map_truncated)? {
                0 => super::RecordRole::Name,
                1 => super::RecordRole::Source,
                2 => super::RecordRole::Backup,
                _ => {
                    return Err(NamespacePreflightError::InvalidRecord(
                        "unknown namespace record role",
                    ))
                }
            };
            let in_claim_lane = lenient_key.starts_with(&super::EXACT_CLAIM_LANE);
            if in_claim_lane != (role != super::RecordRole::Name)
                || (in_claim_lane && (!strict_key.is_empty() || lenient_key[4..] != path))
            {
                return Err(NamespacePreflightError::InvalidRecord(
                    "inconsistent namespace claim",
                ));
            }
            let record = super::SortRecord {
                lenient_key,
                strict_key: (!strict_key.is_empty()).then_some(strict_key),
                path,
                role,
            };
            if record.encoded_len() > MAX_RECORD_BYTES {
                return Err(NamespacePreflightError::InvalidRecord(
                    "record fields exceed maximum size",
                ));
            }
            Ok(Some(record))
        }
    }

    fn map_truncated(error: std::io::Error) -> NamespacePreflightError {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            NamespacePreflightError::InvalidRecord("truncated scratch record")
        } else {
            NamespacePreflightError::Io(error)
        }
    }
}

/// Scans sorted records for aliasing within equal lenient-key groups.
///
/// Every run file is internally checked when it is created (spill or merge),
/// which makes the final single run a complete proof over all records.
struct AliasScanner {
    previous: Option<std::sync::Arc<SortRecord>>,
    pending_ambiguity: Option<(RelativePath, RelativePath)>,
}

impl AliasScanner {
    fn new() -> Self {
        Self {
            previous: None,
            pending_ambiguity: None,
        }
    }

    /// Feed the next record in sorted order.
    ///
    /// Returns the record to emit when it is new, or `None` for an exact
    /// duplicate of the previous record.
    fn observe(&mut self, record: SortRecord) -> Result<Option<std::sync::Arc<SortRecord>>> {
        let Some(previous) = self.previous.as_ref() else {
            let record = std::sync::Arc::new(record);
            self.previous = Some(std::sync::Arc::clone(&record));
            return Ok(Some(record));
        };

        match previous.lenient_key.cmp(&record.lenient_key) {
            Ordering::Equal => {
                if record.duplicate_of(previous)? {
                    return Ok(None);
                }
                // Distinct names alias under lenient folding. Equal strict keys
                // prove the alias under every interpretation of unknown axes.
                if previous.same_strict_key(&record) {
                    return Err(NamespaceCollision {
                        existing: previous.relative_path()?,
                        colliding: record.relative_path()?,
                    }
                    .into());
                }
                if self.pending_ambiguity.is_none() {
                    self.pending_ambiguity =
                        Some((previous.relative_path()?, record.relative_path()?));
                }
            }
            Ordering::Greater => {
                return Err(NamespacePreflightError::InvalidRecord(
                    "scratch run records are out of order",
                ));
            }
            Ordering::Less => {
                self.finish_group()?;
            }
        }
        let record = std::sync::Arc::new(record);
        self.previous = Some(std::sync::Arc::clone(&record));
        Ok(Some(record))
    }

    fn finish_group(&mut self) -> Result<()> {
        if let Some((existing, colliding)) = self.pending_ambiguity.take() {
            return Err(NamespaceAmbiguity {
                existing,
                colliding,
            }
            .into());
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.previous = None;
        self.finish_group()
    }
}

#[derive(Debug)]
struct RunFile {
    path: tempfile::TempPath,
}

/// An active scratch handle, separate from the inactive artifact owner.
struct OpenRun {
    file: tokio::fs::File,
    #[cfg(test)]
    _descriptor: DescriptorGuard,
}

#[cfg(test)]
#[derive(Debug, Default)]
struct DescriptorCounts {
    active: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
struct DescriptorGuard(std::sync::Arc<DescriptorCounts>);

#[cfg(test)]
impl DescriptorGuard {
    fn new(counts: &std::sync::Arc<DescriptorCounts>) -> Self {
        use std::sync::atomic::Ordering::Relaxed;
        let active = counts.active.fetch_add(1, Relaxed) + 1;
        counts.peak.fetch_max(active, Relaxed);
        Self(std::sync::Arc::clone(counts))
    }
}

#[cfg(test)]
impl Drop for DescriptorGuard {
    fn drop(&mut self) {
        self.0
            .active
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl RunFile {
    async fn create(
        #[cfg(test)] counts: &std::sync::Arc<DescriptorCounts>,
    ) -> Result<(Self, OpenRun)> {
        let scratch = tokio::task::spawn_blocking(tempfile::NamedTempFile::new)
            .await
            .map_err(|error| NamespacePreflightError::Worker(error.to_string()))??;
        let (file, path) = scratch.into_parts();
        let opened = OpenRun {
            file: tokio::fs::File::from_std(file),
            #[cfg(test)]
            _descriptor: DescriptorGuard::new(counts),
        };
        Ok((Self { path }, opened))
    }

    async fn open(
        &self,
        #[cfg(test)] counts: &std::sync::Arc<DescriptorCounts>,
    ) -> Result<OpenRun> {
        let file = tokio::fs::File::open(&self.path).await?;
        Ok(OpenRun {
            file,
            #[cfg(test)]
            _descriptor: DescriptorGuard::new(counts),
        })
    }
}

/// Bounded, exact destination-alias preflight over streaming names.
///
/// `record` every selected source name, kept destination name, and (through
/// `record`) their ancestor prefixes; `finish` proves the complete set before
/// mutation. The run buffer holds at most `SpillBudget::run_bytes` plus one
/// maximum-size record, including on deep paths. Merging additionally holds
/// one head per input run and bounded scanner/encoding buffers. Inactive runs
/// hold no descriptors; open scratch files stay within
/// `SpillBudget::merge_fan_in + 1`, accounting for the output.
#[derive(Debug)]
pub struct NamespaceCollisionDetector {
    budget: SpillBudget,
    buffer: Vec<SortRecord>,
    buffered_bytes: usize,
    levels: Vec<Vec<RunFile>>,
    // Bounded LRU shared by leaf and ancestor recordings.
    parents: std::collections::VecDeque<(usize, Option<RelativePath>, NamespaceSemantics)>,
    last_ancestors: Option<(usize, RelativePath)>,
    parent_bytes: Vec<u8>,
    encoded_parent: Option<RelativePath>,
    #[cfg(test)]
    peak_buffered_bytes: usize,
    #[cfg(test)]
    descriptors: std::sync::Arc<DescriptorCounts>,
}

impl Default for NamespaceCollisionDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl NamespaceCollisionDetector {
    pub fn new() -> Self {
        Self::with_budget(SpillBudget::default())
    }

    pub fn with_budget(budget: SpillBudget) -> Self {
        Self {
            budget: SpillBudget {
                run_bytes: budget.run_bytes.max(1),
                merge_fan_in: budget.merge_fan_in.max(2),
            },
            buffer: Vec::new(),
            buffered_bytes: 0,
            levels: Vec::new(),
            parents: std::collections::VecDeque::new(),
            last_ancestors: None,
            parent_bytes: Vec::new(),
            encoded_parent: None,
            #[cfg(test)]
            peak_buffered_bytes: 0,
            #[cfg(test)]
            descriptors: std::sync::Arc::default(),
        }
    }

    /// Qualify and record `path` and every ancestor directory prefix. Exact
    /// rules omit only that parent's child record, never descendant qualification.
    pub async fn record(
        &mut self,
        path: &RelativePath,
        qualification: &dyn NamespaceQualification,
    ) -> Result<()> {
        let qual_id = std::ptr::from_ref(qualification).cast::<()>() as usize;
        let parent = path.parent();
        let semantics = self.parent_semantics(parent.clone(), qualification).await?;
        if !semantics.is_byte_exact() {
            if self.encoded_parent != parent {
                self.parent_bytes = parent.as_ref().map_or_else(Vec::new, |parent| {
                    native_path::encode(parent.as_path().as_os_str())
                });
                self.encoded_parent = parent.clone();
            }
            let record = SortRecord::with_parent(semantics, path, &self.parent_bytes)?;
            self.push_sort_record(record).await?;
        }

        let mut current = parent;
        while let Some(ancestor) = current {
            if self.last_ancestors.as_ref().is_some_and(|(id, recorded)| {
                *id == qual_id && recorded.as_path().starts_with(ancestor.as_path())
            }) {
                break;
            }
            self.record_single(&ancestor, qualification).await?;
            current = ancestor.parent();
        }
        self.last_ancestors = Some((qual_id, path.clone()));
        Ok(())
    }

    async fn record_single(
        &mut self,
        path: &RelativePath,
        qualification: &dyn NamespaceQualification,
    ) -> Result<()> {
        let semantics = self.parent_semantics(path.parent(), qualification).await?;
        self.push_record(path, semantics).await
    }

    /// Directory finalization needs the target's own qualification even when
    /// empty; share the same bounded cache with child collision recordings.
    pub async fn qualify_directory(
        &mut self,
        path: &RelativePath,
        qualification: &dyn NamespaceQualification,
    ) -> Result<()> {
        self.parent_semantics(Some(path.clone()), qualification)
            .await?;
        Ok(())
    }

    async fn parent_semantics(
        &mut self,
        parent: Option<RelativePath>,
        qualification: &dyn NamespaceQualification,
    ) -> Result<NamespaceSemantics> {
        let id = std::ptr::from_ref(qualification).cast::<()>() as usize;
        if let Some(index) = self
            .parents
            .iter()
            .position(|(cached_id, cached, _)| *cached_id == id && *cached == parent)
        {
            let entry = self.parents.remove(index).expect("located cache entry");
            let semantics = entry.2;
            self.parents.push_back(entry);
            return Ok(semantics);
        }
        let ns_parent = parent
            .clone()
            .map_or(NamespaceParent::Root, NamespaceParent::Directory);
        let semantics = qualification.qualify(ns_parent).await?;
        if self.parents.len() == 64 {
            self.parents.pop_front();
        }
        self.parents.push_back((id, parent, semantics));
        Ok(semantics)
    }

    async fn push_record(
        &mut self,
        path: &RelativePath,
        semantics: NamespaceSemantics,
    ) -> Result<()> {
        if semantics.is_byte_exact() {
            return Ok(());
        }
        let record = SortRecord::new(semantics, path)?;
        self.push_sort_record(record).await
    }

    async fn push_sort_record(&mut self, record: SortRecord) -> Result<()> {
        self.buffered_bytes += record.encoded_len();
        self.buffer.push(record);
        #[cfg(test)]
        {
            self.peak_buffered_bytes = self.peak_buffered_bytes.max(self.buffered_bytes);
        }
        if self.buffered_bytes >= self.budget.run_bytes {
            self.spill_run().await?;
        }
        Ok(())
    }

    pub(crate) async fn record_source_claim(&mut self, path: &RelativePath) -> Result<()> {
        self.push_sort_record(SortRecord::claim(path, RecordRole::Source)?)
            .await
    }

    pub(crate) async fn record_backup_claim(&mut self, path: &RelativePath) -> Result<()> {
        self.push_sort_record(SortRecord::claim(path, RecordRole::Backup)?)
            .await
    }

    /// Prove that no two recorded names alias and no in-tree backup occupies
    /// a source-backed destination. Runs complete before any mutation.
    pub async fn finish(mut self) -> Result<()> {
        if self.levels.is_empty() {
            return scan_buffered(std::mem::take(&mut self.buffer));
        }

        self.spill_run().await?;
        let mut remaining: Vec<RunFile> = Vec::new();
        for level in self.levels.drain(..) {
            remaining.extend(level);
        }
        while remaining.len() > self.budget.merge_fan_in {
            let mut next_round: Vec<RunFile> = Vec::new();
            let mut groups = remaining.into_iter().peekable();
            while groups.peek().is_some() {
                let mut group = Vec::new();
                for run in groups.by_ref().take(self.budget.merge_fan_in) {
                    group.push(run);
                }
                if group.len() == 1 {
                    if let Some(run) = group.pop() {
                        next_round.push(run);
                    }
                } else if let Some(run) = self.merge_group(group, true).await? {
                    next_round.push(run);
                }
            }
            remaining = next_round;
        }

        if !remaining.is_empty() {
            self.merge_group(remaining, false).await?;
        }
        Ok(())
    }

    async fn spill_run(&mut self) -> Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let mut records = std::mem::take(&mut self.buffer);
        self.buffered_bytes = 0;
        records.sort_unstable();

        let (mut current_run, mut opened) = RunFile::create(
            #[cfg(test)]
            &self.descriptors,
        )
        .await?;
        let mut writer = tokio::io::BufWriter::new(&mut opened.file);
        let mut scanner = AliasScanner::new();
        let mut payload = Vec::new();
        for record in records {
            let Some(emitted) = scanner.observe(record)? else {
                continue;
            };
            payload.clear();
            emitted.encode(&mut payload);
            writer.write_all(&payload).await?;
        }
        scanner.finish()?;
        writer.flush().await?;
        // Flush completes the Tokio file's pending write before its handle is
        // closed. Keep only the owned cleanup path while this run is inactive.
        drop(writer);
        drop(opened);
        let mut level = 0;
        loop {
            if level >= self.levels.len() {
                self.levels.push(Vec::new());
            }
            self.levels[level].push(current_run);
            if self.levels[level].len() < self.budget.merge_fan_in {
                break;
            }
            let group = std::mem::take(&mut self.levels[level]);
            let Some(merged) = self.merge_group(group, true).await? else {
                break;
            };
            current_run = merged;
            level += 1;
        }
        Ok(())
    }

    /// Merge sorted runs in bounded fan-in, alias-checking the emitted order.
    ///
    /// `write_output` is false for the final round: the records are proven
    /// checked while scanning, so spilling a terminal run would only waste I/O.
    async fn merge_group(
        &mut self,
        group: Vec<RunFile>,
        write_output: bool,
    ) -> Result<Option<RunFile>> {
        debug_assert!(group.len() <= self.budget.merge_fan_in);
        // Only this active merge group opens inputs. `group` retains cleanup
        // ownership until all reads complete, including on early errors.
        let mut files = Vec::with_capacity(group.len());
        for run in &group {
            files.push(
                run.open(
                    #[cfg(test)]
                    &self.descriptors,
                )
                .await?,
            );
        }
        let mut readers: Vec<codec::RecordReader<'_>> = files
            .iter_mut()
            .map(|opened| codec::RecordReader::new(&mut opened.file))
            .collect();
        let mut heads: Vec<Option<SortRecord>> = Vec::with_capacity(readers.len());
        for reader in readers.iter_mut() {
            heads.push(reader.record().await?);
        }

        let (output, mut opened) = if write_output {
            let (run, opened) = RunFile::create(
                #[cfg(test)]
                &self.descriptors,
            )
            .await?;
            (Some(run), Some(opened))
        } else {
            (None, None)
        };
        let mut writer = opened
            .as_mut()
            .map(|opened| tokio::io::BufWriter::new(&mut opened.file));

        let mut scanner = AliasScanner::new();
        loop {
            // Bounded fan-in keeps this linear scan over ≤ merge_fan_in heads cheap.
            let mut next: Option<usize> = None;
            for (index, head) in heads.iter().enumerate() {
                let Some(head) = head else {
                    continue;
                };
                let select = match next {
                    Some(best) => match heads[best].as_ref() {
                        Some(best_head) => head.cmp(best_head) == Ordering::Less,
                        None => true,
                    },
                    None => true,
                };
                if select {
                    next = Some(index);
                }
            }
            let Some(index) = next else {
                break;
            };
            let Some(record) = heads[index].take() else {
                continue;
            };
            heads[index] = readers[index].record().await?;

            if let Some(emitted) = scanner.observe(record)? {
                if let Some(writer) = writer.as_mut() {
                    let mut payload = Vec::new();
                    emitted.encode(&mut payload);
                    writer.write_all(&payload).await?;
                }
            }
        }
        scanner.finish()?;

        let Some(mut writer) = writer else {
            // Check-only round consumed the group for verification alone.
            return Ok(None);
        };
        writer.flush().await?;
        drop(writer);
        drop(opened);
        Ok(output)
    }
}

impl PartialEq for SortRecord {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for SortRecord {}

impl Ord for SortRecord {
    fn cmp(&self, other: &Self) -> Ordering {
        self.lenient_key
            .cmp(&other.lenient_key)
            .then_with(|| {
                if self.strict_key.is_none() && other.strict_key.is_none() {
                    Ordering::Equal
                } else {
                    self.strict_key().cmp(other.strict_key())
                }
            })
            .then_with(|| self.path.cmp(&other.path))
            .then_with(|| self.role.cmp(&other.role))
    }
}
impl PartialOrd for SortRecord {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn scan_buffered(mut records: Vec<SortRecord>) -> Result<()> {
    records.sort_unstable();
    let mut ambiguity = None;
    let mut previous: Option<&SortRecord> = None;
    for record in &records {
        if let Some(prior) = previous {
            if prior.lenient_key != record.lenient_key {
                if let Some(error) = ambiguity.take() {
                    return Err(error);
                }
            } else {
                // Match the spill scanner: duplicate paths must not replace
                // the previous observation, even across different profiles.
                if record.duplicate_of(prior)? {
                    continue;
                }
                if prior.same_strict_key(record) {
                    return Err(NamespaceCollision {
                        existing: prior.relative_path()?,
                        colliding: record.relative_path()?,
                    }
                    .into());
                }
                if ambiguity.is_none() {
                    ambiguity = Some(
                        NamespaceAmbiguity {
                            existing: prior.relative_path()?,
                            colliding: record.relative_path()?,
                        }
                        .into(),
                    );
                }
            }
        }
        previous = Some(record);
    }
    ambiguity.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_keys_match_full_folding_for_every_axis() {
        for case in [Folding::Exact, Folding::Folded, Folding::Unspecified] {
            for normalization in [Folding::Exact, Folding::Folded, Folding::Unspecified] {
                let semantics = NamespaceSemantics {
                    case,
                    normalization,
                };
                for name in [
                    "ABC.txt",
                    "abc.txt",
                    "123-_.",
                    "Straße",
                    "Σςσ",
                    "café",
                    "cafe\u{301}",
                ] {
                    let path = rel(&format!("parent/{name}"));
                    let record = SortRecord::new(semantics, &path).unwrap();
                    for lenient in [false, true] {
                        let mut expected = (native_path::encode(OsStr::new("parent")).len() as u32)
                            .to_be_bytes()
                            .to_vec();
                        expected.extend_from_slice(&native_path::encode(OsStr::new("parent")));
                        if !lenient && !name.is_ascii() {
                            expected.extend_from_slice(&native_path::encode(OsStr::new(name)));
                        } else {
                            let folded = match (
                                semantics.folds_case(lenient),
                                semantics.folds_normalization(lenient),
                            ) {
                                (true, true) => {
                                    name.nfd().default_case_fold().nfd().collect::<String>()
                                }
                                (true, false) => name.chars().default_case_fold().collect(),
                                (false, true) => name.nfd().collect(),
                                (false, false) => {
                                    expected
                                        .extend_from_slice(&native_path::encode(OsStr::new(name)));
                                    String::new()
                                }
                            };
                            expected.extend_from_slice(folded.as_bytes());
                        }
                        assert_eq!(
                            if lenient {
                                record.lenient_key.as_slice()
                            } else {
                                record.strict_key()
                            },
                            expected,
                            "{semantics:?}: {name}"
                        );
                    }
                    if cfg!(unix) && name.is_ascii() && case != Folding::Unspecified {
                        assert!(record.strict_key.is_none());
                    }
                    let mut encoded = Vec::new();
                    record.encode(&mut encoded);
                    assert_eq!(record.encoded_len(), encoded.len());
                }
            }
        }
    }

    #[tokio::test]
    async fn compact_strict_keys_round_trip_through_spill_codec() {
        let mut file = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        let records = [
            SortRecord::new(insensitive(), &rel("dir/ASCII")).unwrap(),
            SortRecord::new(NamespaceSemantics::UNSPECIFIED, &rel("dir/ASCII")).unwrap(),
            SortRecord::new(insensitive(), &rel("dir/Straße")).unwrap(),
        ];
        let mut bytes = Vec::new();
        for record in &records {
            record.encode(&mut bytes);
        }
        file.write_all(&bytes).await.unwrap();
        use tokio::io::AsyncSeekExt;
        file.rewind().await.unwrap();
        let mut reader = codec::RecordReader::new(&mut file);
        for record in records {
            assert_eq!(reader.record().await.unwrap(), Some(record));
        }
        assert_eq!(reader.record().await.unwrap(), None);
    }

    #[test]
    fn buffered_and_spill_scanners_keep_the_same_duplicate_observation() {
        let mut records = vec![
            SortRecord::new(NamespaceSemantics::UNSPECIFIED, &rel("dir/A")).unwrap(),
            SortRecord::new(insensitive(), &rel("dir/A")).unwrap(),
            SortRecord::new(insensitive(), &rel("dir/a")).unwrap(),
        ];
        assert!(matches!(
            scan_buffered(records.clone()),
            Err(NamespacePreflightError::Ambiguity(_))
        ));
        records.sort_unstable();
        let mut scanner = AliasScanner::new();
        for record in records {
            scanner.observe(record).unwrap();
        }
        assert!(matches!(
            scanner.finish(),
            Err(NamespacePreflightError::Ambiguity(_))
        ));
    }

    fn rel(path: &str) -> RelativePath {
        RelativePath::new(path).unwrap()
    }

    #[test]
    fn scanned_parents_only_keep_literal_containing_paths_in_order() {
        let mut parents = ScannedParents {
            paths: Some(BTreeSet::new()),
            bytes: 0,
        };
        for path in [
            "z/one",
            "root-file",
            "empty-dir",
            "dir/two",
            "dir/one",
            "Dir/one",
            "dir/nested/file",
        ] {
            parents.observe(&rel(path));
        }
        assert_eq!(
            parents
                .into_paths()
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            ["Dir", "dir", "dir/nested", "z"].map(rel)
        );
    }

    #[test]
    fn scanned_parents_discard_all_candidates_when_wide_or_deep_budget_overflows() {
        for deep in [false, true] {
            let mut parents = ScannedParents {
                paths: Some(BTreeSet::new()),
                bytes: 0,
            };
            // Deep native paths use exactly 1024 bytes each. The byte
            // limit is reached before the set would hit the count limit.
            let suffix = if deep {
                format!("{}xxx", "/abcdefgh".repeat(113))
            } else {
                String::new()
            };
            let limit = if deep {
                MAX_SCANNED_PARENT_BYTES / 1024
            } else {
                MAX_SCANNED_PARENTS
            };
            for i in 0..limit {
                parents.observe(&rel(&format!("{i:04}{suffix}/child")));
            }
            assert_eq!(parents.paths.as_ref().unwrap().len(), limit);
            if deep {
                assert_eq!(parents.bytes, MAX_SCANNED_PARENT_BYTES);
            }
            parents.observe(&rel(&format!("0000{suffix}/another-child")));
            assert_eq!(parents.paths.as_ref().unwrap().len(), limit);
            parents.observe(&rel("over-budget/child"));
            parents.observe(&rel("later/child"));
            assert!(parents.into_paths().is_none());
        }
    }

    fn insensitive() -> NamespaceSemantics {
        NamespaceSemantics::CASE_AND_NORMALIZATION_FOLDED
    }

    fn tiny_budget() -> SpillBudget {
        SpillBudget {
            run_bytes: 1,
            merge_fan_in: 2,
        }
    }

    async fn detect(
        semantics: NamespaceSemantics,
        budget: SpillBudget,
        paths: &[&str],
    ) -> Result<()> {
        let mut detector = NamespaceCollisionDetector::with_budget(budget);
        let qualification = FixedNamespaceQualification(semantics);
        for path in paths {
            detector.record(&rel(path), &qualification).await?;
        }
        detector.finish().await
    }

    #[tokio::test]
    async fn backup_claim_conflicts_survive_buffering_and_run_merges() {
        for run_bytes in [1, 4096] {
            for has_source in [false, true] {
                let mut detector = NamespaceCollisionDetector::with_budget(SpillBudget {
                    run_bytes,
                    merge_fan_in: 2,
                });
                detector
                    .record_backup_claim(&rel("report.bak"))
                    .await
                    .unwrap();
                detector
                    .record_backup_claim(&rel("report.bak"))
                    .await
                    .unwrap();
                if has_source {
                    detector
                        .record_source_claim(&rel("report.bak"))
                        .await
                        .unwrap();
                }
                let result = detector.finish().await;
                if has_source {
                    assert!(matches!(
                        result,
                        Err(NamespacePreflightError::BackupOverlapsDestination(path))
                            if path == rel("report.bak")
                    ));
                } else {
                    result.unwrap();
                }
            }
        }
    }

    #[tokio::test]
    async fn case_folding_detects_collision() {
        let error = detect(
            insensitive(),
            tiny_budget(),
            &["foo/bar.txt", "FOO/BAR.TXT"],
        )
        .await
        .unwrap_err();
        let NamespacePreflightError::Collision(collision) = error else {
            panic!("expected definitive collision, got: {error}");
        };
        // Ancestor prefixes sort before deeper names, so the directory-level
        // alias is reported first; it is the root cause of the leaf alias.
        assert_eq!(collision.existing, rel("FOO"));
        assert_eq!(collision.colliding, rel("foo"));
    }

    struct ParentProfiles(fn(&NamespaceParent) -> NamespaceSemantics);

    impl NamespaceQualification for ParentProfiles {
        fn qualify<'a>(
            &'a self,
            parent: NamespaceParent,
        ) -> BoxFuture<'a, Result<NamespaceSemantics>> {
            Box::pin(async move { Ok((self.0)(&parent)) })
        }

        fn validate_backup_address(&self, _path: RelativePath) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }

        fn seal(&self) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    async fn detect_parents(
        qualification: &dyn NamespaceQualification,
        budget: SpillBudget,
        paths: &[&str],
    ) -> Result<()> {
        let mut detector = NamespaceCollisionDetector::with_budget(budget);
        for path in paths {
            detector.record(&rel(path), qualification).await?;
        }
        detector.finish().await
    }

    #[tokio::test]
    async fn byte_exact_root_does_not_skip_folded_descendants() {
        let qualification = ParentProfiles(|parent| match parent {
            NamespaceParent::Root => NamespaceSemantics::BYTE_EXACT,
            NamespaceParent::Directory(_) => insensitive(),
        });
        for budget in [SpillBudget::default(), tiny_budget()] {
            let error = detect_parents(&qualification, budget, &["child/A", "child/a"])
                .await
                .unwrap_err();
            assert!(
                matches!(error, NamespacePreflightError::Collision(collision)
                if collision.existing == rel("child/A") && collision.colliding == rel("child/a"))
            );
        }
    }

    #[tokio::test]
    async fn exact_parent_spellings_and_individual_profiles_scope_child_keys() {
        let qualification = ParentProfiles(|parent| match parent {
            NamespaceParent::Directory(path) if path == &rel("Dir") => insensitive(),
            _ => NamespaceSemantics::BYTE_EXACT,
        });
        // Root admits both spellings; Dir folds its children, dir does not.
        // Neither child profile may fold the parent spelling or govern siblings.
        detect_parents(&qualification, tiny_budget(), &["Dir/A", "dir/A", "dir/a"])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ancestor_aliases_are_checked_even_when_their_children_are_exact() {
        let qualification = ParentProfiles(|parent| match parent {
            NamespaceParent::Root => insensitive(),
            NamespaceParent::Directory(_) => NamespaceSemantics::BYTE_EXACT,
        });
        let error = detect_parents(&qualification, tiny_budget(), &["Dir/x", "dir/y"])
            .await
            .unwrap_err();
        assert!(
            matches!(error, NamespacePreflightError::Collision(collision)
            if collision.existing == rel("Dir") && collision.colliding == rel("dir"))
        );
    }

    #[tokio::test]
    async fn unicode_parent_does_not_weaken_ascii_child_collision_proof() {
        let error = detect(insensitive(), tiny_budget(), &["café/A", "café/a"])
            .await
            .unwrap_err();
        assert!(matches!(error, NamespacePreflightError::Collision(_)));
    }

    #[tokio::test]
    async fn unknown_profile_is_classified_per_parent() {
        let qualification = ParentProfiles(|parent| match parent {
            NamespaceParent::Directory(path) if path == &rel("unknown") => {
                NamespaceSemantics::UNSPECIFIED
            }
            _ => NamespaceSemantics::BYTE_EXACT,
        });
        let error = detect_parents(&qualification, tiny_budget(), &["unknown/A", "unknown/a"])
            .await
            .unwrap_err();
        assert!(matches!(error, NamespacePreflightError::Ambiguity(_)));
    }

    #[tokio::test]
    async fn wide_folded_directory_under_exact_root_keeps_sort_bounds() {
        use std::sync::atomic::Ordering::Relaxed;
        let qualification = ParentProfiles(|parent| match parent {
            NamespaceParent::Root => NamespaceSemantics::BYTE_EXACT,
            NamespaceParent::Directory(_) => insensitive(),
        });
        let budget = SpillBudget {
            run_bytes: 128,
            merge_fan_in: 2,
        };
        let mut detector = NamespaceCollisionDetector::with_budget(budget);
        let counts = std::sync::Arc::clone(&detector.descriptors);
        let largest_record = SortRecord::new(insensitive(), &rel("child/name-0000"))
            .unwrap()
            .encoded_len();
        for index in 0..1024 {
            detector
                .record(&rel(&format!("child/name-{index:04}")), &qualification)
                .await
                .unwrap();
            assert_eq!(counts.active.load(Relaxed), 0);
        }
        assert!(detector.peak_buffered_bytes <= budget.run_bytes + largest_record);
        assert!(counts.peak.load(Relaxed) <= budget.merge_fan_in + 1);
        // The collision must also be found across existing spill boundaries.
        let outcome = match detector
            .record(&rel("child/NAME-1000"), &qualification)
            .await
        {
            Err(error) => Err(error),
            Ok(()) => detector.finish().await,
        };
        assert!(matches!(
            outcome,
            Err(NamespacePreflightError::Collision(_))
        ));
        assert_eq!(counts.active.load(Relaxed), 0);
    }

    #[tokio::test]
    async fn fixed_byte_exact_mode_skips_child_records() {
        detect(
            NamespaceSemantics::BYTE_EXACT,
            tiny_budget(),
            &["foo.txt", "FOO.TXT"],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unicode_normalization_reports_ambiguity() {
        let nfc = "caf\u{e9}.txt";
        let nfd = "cafe\u{301}.txt";
        let error = detect(insensitive(), tiny_budget(), &[nfc, nfd])
            .await
            .unwrap_err();
        let NamespacePreflightError::Ambiguity(ambiguity) = error else {
            panic!("expected unqualified Unicode ambiguity, got: {error}");
        };
        // Reports in native byte order: the NFD spelling sorts first.
        assert_eq!(ambiguity.existing, rel(nfd));
        assert_eq!(ambiguity.colliding, rel(nfc));
    }

    #[tokio::test]
    async fn full_unicode_casefold_aliases_are_ambiguous() {
        for pair in [["Straße", "STRASSE"], ["σ", "ς"], ["ﬃ", "ffi"]] {
            let error = detect(insensitive(), tiny_budget(), &pair)
                .await
                .expect_err("lowercasing is not sufficient for native casefold aliases");
            assert!(matches!(error, NamespacePreflightError::Ambiguity(_)));
            // Proven byte-exact directories still admit these distinct names.
            detect(NamespaceSemantics::BYTE_EXACT, tiny_budget(), &pair)
                .await
                .unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn generic_unicode_check_classifies_native_alias_examples_as_ambiguity() {
        // This exercises generic folding, not native directory qualification.
        let root = tempfile::tempdir().unwrap();
        for (index, pair) in [["Straße", "STRASSE"], ["σ", "ς"], ["ﬃ", "ffi"]]
            .into_iter()
            .enumerate()
        {
            let parent = root.path().join(index.to_string());
            std::fs::create_dir(&parent).unwrap();
            std::fs::create_dir(parent.join(pair[0])).unwrap();
            match std::fs::create_dir(parent.join(pair[1])) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    assert!(
                        matches!(
                            detect(insensitive(), tiny_budget(), &pair).await,
                            Err(NamespacePreflightError::Ambiguity(_))
                        ),
                        "generic Unicode folding must not claim native proof: {pair:?}"
                    );
                }
                result => result.unwrap(),
            }
        }
    }

    #[tokio::test]
    async fn distinct_paths_do_not_collide() {
        detect(
            insensitive(),
            tiny_budget(),
            &["a/b.txt", "a/c.txt", "b/b.txt"],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn exact_duplicates_do_not_collide() {
        detect(
            insensitive(),
            tiny_budget(),
            &["foo/bar.txt", "foo/bar.txt"],
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn parent_directory_case_collision_detected() {
        let error = detect(
            insensitive(),
            tiny_budget(),
            &["Dir/file1.txt", "dir/file2.txt"],
        )
        .await
        .unwrap_err();
        let NamespacePreflightError::Collision(collision) = error else {
            panic!("expected definitive collision, got: {error}");
        };
        assert_eq!(collision.existing, rel("Dir"));
        assert_eq!(collision.colliding, rel("dir"));
    }

    #[tokio::test]
    async fn component_delimiters_prevent_concatenation_collision() {
        detect(insensitive(), tiny_budget(), &["a/bc", "ab/c"])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn unknown_semantics_report_ambiguity() {
        let error = detect(
            NamespaceSemantics::UNSPECIFIED,
            tiny_budget(),
            &["foo", "FOO"],
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            NamespacePreflightError::Ambiguity(NamespaceAmbiguity { .. })
        ));
    }

    #[tokio::test]
    async fn unknown_normalization_still_proves_case_collisions() {
        // Case folding is known; only normalization is unknown. `foo`/`FOO`
        // collide under every interpretation (same strict key), while NFC/NFD
        // spellings are only a normalization ambiguity.
        let semantics = NamespaceSemantics {
            case: Folding::Folded,
            normalization: Folding::Unspecified,
        };
        let error = detect(semantics, tiny_budget(), &["foo", "FOO"])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NamespacePreflightError::Collision(NamespaceCollision { .. })
        ));

        let nfc = "caf\u{e9}.txt";
        let nfd = "cafe\u{301}.txt";
        let error = detect(semantics, tiny_budget(), &[nfc, nfd])
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NamespacePreflightError::Ambiguity(NamespaceAmbiguity { .. })
        ));
    }

    #[tokio::test]
    async fn deep_path_spills_between_ancestor_records() {
        let path = rel(&vec!["component"; 256].join("/"));
        let budget = SpillBudget {
            run_bytes: 256,
            merge_fan_in: 2,
        };
        let largest_record = SortRecord::new(insensitive(), &path).unwrap().encoded_len();
        let mut detector = NamespaceCollisionDetector::with_budget(budget);
        detector
            .record(&path, &FixedNamespaceQualification(insensitive()))
            .await
            .unwrap();
        // All ancestors fit this single-record maximum, not a depth-dependent
        // sum. Measure the peak at every append, before any spill resets it.
        assert!(detector.peak_buffered_bytes <= budget.run_bytes + largest_record);
        assert!(detector.buffered_bytes < budget.run_bytes);
        detector.finish().await.unwrap();
    }

    #[tokio::test]
    async fn inactive_levels_close_descriptors_and_clean_scratch() {
        use std::sync::atomic::Ordering::Relaxed;

        let mut detector = NamespaceCollisionDetector::with_budget(tiny_budget());
        let qualification = FixedNamespaceQualification(insensitive());
        let counts = std::sync::Arc::clone(&detector.descriptors);
        // 127 one-record runs leave seven occupied binary merge levels, more
        // than the three permitted active descriptors (two inputs + output).
        for index in 0..127 {
            detector
                .record(&rel(&format!("name-{index:03}")), &qualification)
                .await
                .unwrap();
            assert_eq!(counts.active.load(Relaxed), 0);
        }
        assert_eq!(
            detector
                .levels
                .iter()
                .filter(|level| !level.is_empty())
                .count(),
            7
        );
        let scratch: Vec<_> = detector
            .levels
            .iter()
            .flatten()
            .map(|run| run.path.to_path_buf())
            .collect();
        detector.finish().await.unwrap();
        assert_eq!(counts.active.load(Relaxed), 0);
        assert_eq!(counts.peak.load(Relaxed), tiny_budget().merge_fan_in + 1);
        assert!(scratch.iter().all(|path| !path.exists()));
    }

    #[tokio::test]
    async fn merge_collision_closes_handles_and_removes_owned_runs() {
        use std::sync::atomic::Ordering::Relaxed;

        let mut detector = NamespaceCollisionDetector::with_budget(tiny_budget());
        let qualification = FixedNamespaceQualification(insensitive());
        detector
            .record(&rel("alias"), &qualification)
            .await
            .unwrap();
        let scratch = detector.levels[0][0].path.to_path_buf();
        let counts = std::sync::Arc::clone(&detector.descriptors);
        let error = detector
            .record(&rel("ALIAS"), &qualification)
            .await
            .unwrap_err();
        assert!(matches!(error, NamespacePreflightError::Collision(_)));
        assert_eq!(counts.active.load(Relaxed), 0);
        assert!(counts.peak.load(Relaxed) <= tiny_budget().merge_fan_in + 1);
        assert!(!scratch.exists());
    }

    #[tokio::test]
    async fn wide_tree_spills_and_merges_within_budget() {
        // 4096 names with one alias far from the others; tiny budgets force
        // many sorted runs and multi-round fan-in-2 merging.
        let mut paths: Vec<String> = (0..4095).map(|i| format!("dir-{i:04}/file")).collect();
        paths.push("DIR-4000/FILE".to_string());
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let error = detect(insensitive(), tiny_budget(), &refs)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NamespacePreflightError::Collision(NamespaceCollision { .. })
        ));
    }

    #[tokio::test]
    async fn wide_tree_without_aliases_survives_spilling() {
        let paths: Vec<String> = (0..4096)
            .map(|i| format!("dir-{i:04}/file-{i:04}"))
            .collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        detect(insensitive(), tiny_budget(), &refs).await.unwrap();
    }

    #[tokio::test]
    async fn multi_run_aliases_are_detected_across_spill_boundaries() {
        // One record per run (run_bytes=1) and fan-in 2 force two merge rounds;
        // each alias pair meets only in the final cross-run merge.
        let paths = ["a-1", "b-1", "A-1", "B-1"];
        let error = detect(insensitive(), tiny_budget(), &paths)
            .await
            .unwrap_err();
        let NamespacePreflightError::Collision(collision) = error else {
            panic!("expected definitive collision, got: {error}");
        };
        assert_eq!(collision.existing, rel("A-1"));
        assert_eq!(collision.colliding, rel("a-1"));
    }

    #[test]
    fn wire_mapping_round_trips_all_folding_combinations() {
        use crate::protocol::WireNamespaceSemantics;

        for case in [Folding::Exact, Folding::Folded, Folding::Unspecified] {
            for normalization in [Folding::Exact, Folding::Folded, Folding::Unspecified] {
                let semantics = NamespaceSemantics {
                    case,
                    normalization,
                };
                let wire = WireNamespaceSemantics::from(semantics);
                assert_eq!(NamespaceSemantics::from(wire), semantics);
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unqualified_byte_collation_cannot_admit_xfs_latin1_aliases() {
        use std::os::unix::ffi::OsStringExt;
        for byte in [0xc0, 0xe0] {
            let path = RelativePath::new(std::ffi::OsString::from_vec(vec![byte, b'~'])).unwrap();
            let mut detector = NamespaceCollisionDetector::new();
            let qualification = FixedNamespaceQualification(NamespaceSemantics::UNSPECIFIED);
            assert!(matches!(
                detector.record(&path, &qualification).await,
                Err(NamespacePreflightError::UnqualifiedByteCollation(_))
            ));
            let mut exact = NamespaceCollisionDetector::new();
            exact
                .record(
                    &path,
                    &FixedNamespaceQualification(NamespaceSemantics::BYTE_EXACT),
                )
                .await
                .unwrap();
            exact.finish().await.unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn non_utf8_paths_round_trip_without_false_aliases() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let raw = RelativePath::new(std::path::PathBuf::from(OsString::from_vec(vec![
            b'a', 0xff, b'b',
        ])))
        .unwrap();
        let mut detector = NamespaceCollisionDetector::with_budget(tiny_budget());
        let qualification = FixedNamespaceQualification(insensitive());
        detector.record(&raw, &qualification).await.unwrap();
        detector.record(&rel("c"), &qualification).await.unwrap();
        detector.finish().await.unwrap();
    }
}
