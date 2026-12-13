//! Run-owned destination directory bindings. Two scratch FDs, one held anchor,
//! bounded paths, and shared authenticated ancestor references (not one FD/name).
mod wire_profile;
use super::*;
use crate::engine::namespace::{
    Folding, NamespaceParent, NamespacePreflightError, NamespaceQualification, NamespaceSemantics,
    Result as NamespaceResult,
};
use crate::fs_util::namespace::{
    mount_capabilities, qualify_directory, DirectoryNamespace, DirectoryUse, MountCapabilities,
    MountClass,
};
use crate::scratch_index::ScratchIndex;
use futures::future::BoxFuture;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::FileExt;
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, RwLock};

const MAX_PATH: usize = 64 * 1024;
const MAX_RECORD: usize = MAX_PATH + 128;
const RESIDENT_TAPE_LIMIT: usize = 1024 * 1024;
type Key = [u8; 32];
pub(super) type Shared = Arc<Mutex<Catalogue>>;

/// In-memory copy of catalogue records for sealed, all-observed reads.
///
/// The catalogue mutex serializes every sealed read behind one lock;
/// under hundreds of concurrent finalization/commit tasks the waits
/// dominate. The mirror is maintained on each insert while the tape is
/// resident and dropped (with fallback to locked reads) when the tape
/// spills. Readers only use it when sealed and unpoisoned and only for
/// all-observed chains, so creation-gate synchronization and exact
/// locked-path errors are preserved for every other case.
pub(super) struct Mirror {
    map: RwLock<HashMap<Key, Record>>,
    sealed: AtomicBool,
    poisoned: AtomicBool,
    enabled: AtomicBool,
}

impl Mirror {
    fn new(enabled: bool) -> Self {
        Self {
            map: RwLock::new(HashMap::new()),
            sealed: AtomicBool::new(false),
            poisoned: AtomicBool::new(false),
            enabled: AtomicBool::new(enabled),
        }
    }
}

// A bounded hint for planning only. Catalogue::seal rechecks original bindings
// and profiles against native directories before any mutation is admitted.
#[derive(Default)]
struct PlanningProfiles {
    recent: VecDeque<(PathBuf, DirectoryNamespace)>,
    writable_parent: Option<PathBuf>,
    // Only top-level absences from the bounded SOURCE hint set.
    predicted: BTreeMap<PathBuf, DirectoryNamespace>,
}
const PLANNING_PROFILES: usize = 8;

/// The same concrete owner is retained by the destination and qualification RPC.
#[derive(Clone)]
pub struct DestinationNamespace {
    owner: Shared,
    prefix: PathBuf,
    mount_policy: DestinationMountPolicy,
    pub(super) pending_copied_root: bool,
    planning_profiles: Arc<Mutex<Option<PlanningProfiles>>>,
    mirror: Option<Arc<Mirror>>,
}
impl std::fmt::Debug for DestinationNamespace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DestinationNamespace")
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

fn invalid() -> RootedFsError {
    RootedFsError::NamespaceCatalogueTerminal
}
fn key(path: &Path) -> Key {
    let mut h = blake3::Hasher::new();
    h.update(b"sy/destination-namespace/path/v1\0");
    h.update(path.as_os_str().as_bytes());
    *h.finalize().as_bytes()
}
fn ordinal(n: u64) -> Key {
    let mut h = blake3::Hasher::new();
    h.update(b"sy/destination-namespace/record/v1\0");
    h.update(&n.to_le_bytes());
    *h.finalize().as_bytes()
}
fn bounded(path: &Path) -> Result<()> {
    if path.as_os_str().as_bytes().len() > MAX_PATH
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(RootedFsError::InvalidRelativePath);
    }
    Ok(())
}
fn axes(s: NamespaceSemantics) -> [u8; 2] {
    fn axis(f: Folding) -> u8 {
        match f {
            Folding::Exact => 0,
            Folding::Folded => 1,
            Folding::Unspecified => 2,
        }
    }
    [axis(s.case), axis(s.normalization)]
}
fn decode_axes(b: &[u8]) -> Result<NamespaceSemantics> {
    fn axis(b: u8) -> Result<Folding> {
        match b {
            0 => Ok(Folding::Exact),
            1 => Ok(Folding::Folded),
            2 => Ok(Folding::Unspecified),
            _ => Err(invalid()),
        }
    }
    Ok(NamespaceSemantics {
        case: axis(b[0])?,
        normalization: axis(b[1])?,
    })
}

#[derive(Clone)]
struct Record {
    parent: Key,
    name: OsString,
    observed: Option<(u64, u64)>,
    profile: DirectoryNamespace,
}
impl Record {
    fn encode(&self, k: Key) -> Vec<u8> {
        let mut b = Vec::with_capacity(112 + self.name.as_bytes().len());
        b.extend_from_slice(&k);
        b.extend_from_slice(&self.parent);
        b.push(u8::from(self.observed.is_some()));
        let (dev, ino) = self.observed.unwrap_or((0, 0));
        for n in [dev, ino] {
            b.extend_from_slice(&n.to_le_bytes());
        }
        b.extend_from_slice(&axes(self.profile.semantics));
        b.push(u8::from(self.profile.inherits));
        for n in self.profile.filesystem {
            b.extend_from_slice(&n.to_le_bytes());
        }
        b.push(self.profile.mount.class as u8);
        b.push(u8::from(self.profile.mount.enforces_private_permissions));
        b.extend_from_slice(
            &self
                .profile
                .mount
                .mount_id
                .unwrap_or_default()
                .to_le_bytes(),
        );
        b.extend_from_slice(self.name.as_bytes());
        b
    }
    fn decode(b: &[u8]) -> Result<(Key, Self)> {
        if b.len() < 118 || b[64] > 1 || b[83] > 1 || b[109] > 1 {
            return Err(invalid());
        }
        let u64_at = |i| -> Result<u64> {
            Ok(u64::from_le_bytes(
                b[i..i + 8].try_into().map_err(|_| invalid())?,
            ))
        };
        let k = b[..32].try_into().map_err(|_| invalid())?;
        let parent = b[32..64].try_into().map_err(|_| invalid())?;
        let name = OsStr::from_bytes(&b[118..]).to_owned();
        let mount_id = u64_at(110)?;
        let mount = MountCapabilities::new(
            MountClass::from_code(b[108]).ok_or_else(invalid)?,
            b[109] != 0,
            (mount_id != 0).then_some(mount_id),
        );
        if name.as_bytes().contains(&0) || name.as_bytes().contains(&b'/') {
            return Err(invalid());
        }
        Ok((
            k,
            Self {
                parent,
                name,
                observed: if b[64] == 1 {
                    Some((u64_at(65)?, u64_at(73)?))
                } else {
                    None
                },
                profile: DirectoryNamespace {
                    semantics: decode_axes(&b[81..83])?,
                    inherits: b[83] != 0,
                    filesystem: [u64_at(84)?, u64_at(92)?, u64_at(100)?],
                    mount,
                },
            },
        ))
    }
    fn observed(fd: RawFd, parent: Key, name: OsString) -> Result<Self> {
        let stat = stat_fd(fd)?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(invalid());
        }
        // SAFETY: caller retains the live directory for this synchronous query.
        let profile = qualify_directory(
            unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) },
            DirectoryUse::Destination,
        )?;
        Ok(Self {
            parent,
            name,
            observed: Some((stat.st_dev as u64, stat.st_ino as u64)),
            profile,
        })
    }
    fn prediction(parent: Key, name: OsString, profile: DirectoryNamespace) -> Self {
        Self {
            parent,
            name,
            observed: None,
            profile: if profile.inherits {
                profile
            } else {
                DirectoryNamespace {
                    semantics: NamespaceSemantics::UNSPECIFIED,
                    filesystem: [0; 3],
                    mount: profile.mount,
                    inherits: false,
                }
            },
        }
    }
    fn verify(&self, fd: RawFd, path: &Path) -> Result<()> {
        let static_profile = self.profile.has_static_directory_profile();
        #[cfg(target_os = "linux")]
        if let Some(mount_id) = self.profile.mount.mount_id.filter(|_| static_profile) {
            // SAFETY: the caller retains this FD for the entire check.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) };
            if let Some(binding) = crate::fs_util::namespace::directory_binding(fd)? {
                if !binding.is_directory {
                    return Err(invalid());
                }
                if self.observed != Some(binding.inode) || binding.mount_id != mount_id {
                    return Err(RootedFsError::DestinationChanged(path.to_path_buf()));
                }
                return Ok(());
            }
        }
        self.verify_inode(fd, path)?;
        if static_profile {
            // Inode identity pins a volume-wide profile, but on Linux another
            // mount of that inode can still apply different mount options.
            #[cfg(target_os = "linux")]
            if let Some(expected) = self.profile.mount.mount_id {
                // SAFETY: the directory binding keeps this FD live.
                if crate::fs_util::namespace::mount_id(unsafe { BorrowedFd::borrow_raw(fd) })?
                    != Some(expected)
                {
                    return Err(RootedFsError::DestinationChanged(path.to_path_buf()));
                }
            }
            return Ok(());
        }
        // The full profile comparison includes the mount ID; do not query it
        // again separately for a filesystem that needs requalification.
        // SAFETY: caller retains the live directory for this synchronous query.
        let profile = qualify_directory(
            unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) },
            DirectoryUse::Destination,
        )?;
        if self.profile != profile {
            return Err(RootedFsError::DestinationChanged(path.to_path_buf()));
        }
        Ok(())
    }

    fn verify_inode(&self, fd: RawFd, path: &Path) -> Result<()> {
        let stat = stat_fd(fd)?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(invalid());
        }
        if self.observed != Some((stat.st_dev as u64, stat.st_ino as u64)) {
            return Err(RootedFsError::DestinationChanged(path.to_path_buf()));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn try_verify_fixed_mode_fuse(&self, fd: BorrowedFd<'_>, path: &Path) -> Result<bool> {
        if self.profile.mount.enforces_private_permissions
            || !matches!(
                self.profile.mount.class,
                MountClass::Fuse | MountClass::Ntfs3g
            )
        {
            return Ok(false);
        }
        let Some(profile) = crate::fs_util::namespace::fixed_mode_fuse_directory(fd)? else {
            return Ok(false);
        };
        self.verify_inode(fd.as_raw_fd(), path)?;
        if self.profile != profile {
            return Err(RootedFsError::DestinationChanged(path.to_path_buf()));
        }
        Ok(true)
    }

    fn open_verified(
        &self,
        parent: RawFd,
        name: &OsStr,
        path: &Path,
        _binding_only: bool,
    ) -> Result<OwnedFd> {
        #[cfg(target_os = "linux")]
        if _binding_only
            && !self.profile.mount.enforces_private_permissions
            && matches!(
                self.profile.mount.class,
                MountClass::Fuse | MountClass::Ntfs3g
            )
        {
            let fd = open_directory_binding_at(parent, name)
                .map_err(|error| observed_open_error(error, path))?;
            if self.try_verify_fixed_mode_fuse(fd.as_fd(), path)? {
                return Ok(fd);
            }
        }
        let fd = open_dir_at(parent, name).map_err(|error| observed_open_error(error, path))?;
        self.verify(fd.as_raw_fd(), path)?;
        Ok(fd)
    }
}

pub(super) struct Catalogue {
    // Single-level mkdirs under already observed parents can share the gate.
    // Compound path creation and readers of pending ancestors exclude them.
    creation: Arc<RwLock<()>>,
    anchor: Arc<OwnedFd>,
    mount_policy: DestinationMountPolicy,
    index: ScratchIndex<48>,
    tape: File,
    tape_buffer: Option<Vec<u8>>,
    end: u64,
    count: u64,
    healthy: bool,
    sealed: bool,
    uniform: Option<DirectoryNamespace>,
    mirror: Arc<Mirror>,
}
#[derive(Clone, Copy)]
enum WalkCheck {
    Binding,
    Literal,
    WriteParent,
    PredictAbsence,
    #[cfg(target_os = "macos")]
    SpellingParent,
}

impl Catalogue {
    fn new(
        anchor: Arc<OwnedFd>,
        buffer_small: bool,
        mount_policy: DestinationMountPolicy,
        path: &Path,
    ) -> Result<Self> {
        let root = Record::observed(anchor.as_raw_fd(), key(Path::new("")), OsString::new())?;
        mount_policy.validate(root.profile.mount, path)?;
        let mut index = ScratchIndex::new()?;
        if buffer_small {
            index.buffer_small_index()?;
        }
        let mut c = Self {
            creation: Arc::new(RwLock::new(())),
            anchor,
            mount_policy,
            index,
            tape: tempfile::tempfile()?,
            tape_buffer: buffer_small.then(Vec::new),
            end: 0,
            count: 0,
            healthy: true,
            sealed: false,
            uniform: Some(root.profile).filter(|p| {
                p.inherits
                    && p.semantics.case != Folding::Unspecified
                    && p.semantics.normalization != Folding::Unspecified
            }),
            mirror: Arc::new(Mirror::new(buffer_small)),
        };
        c.insert(key(Path::new("")), &root)?;
        Ok(c)
    }
    fn operation<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if !self.healthy {
            return Err(invalid());
        }
        self.healthy = false;
        let tape_len = match &self.tape_buffer {
            Some(buf) => buf.len() as u64,
            None => self.tape.metadata()?.len(),
        };
        if tape_len != self.end {
            self.mirror.poisoned.store(true, Ordering::Relaxed);
            return Err(invalid());
        }
        let result = f(self);
        if result.is_ok() {
            self.healthy = true;
        } else {
            // A failed operation leaves `healthy` false permanently, which
            // is exactly the mirror's terminal poison state.
            self.mirror.poisoned.store(true, Ordering::Relaxed);
        }
        result
    }
    fn read_locator(&mut self, locator: [u8; 48]) -> Result<(Key, Record)> {
        let offset = u64::from_le_bytes(locator[..8].try_into().map_err(|_| invalid())?);
        let length = u64::from_le_bytes(locator[8..16].try_into().map_err(|_| invalid())?);
        if length > MAX_RECORD as u64 || offset.checked_add(length).is_none_or(|end| end > self.end)
        {
            return Err(invalid());
        }
        if let Some(buf) = &self.tape_buffer {
            let start = usize::try_from(offset).map_err(|_| invalid())?;
            let end = start.checked_add(length as usize).ok_or_else(invalid)?;
            let slice = buf.get(start..end).ok_or_else(invalid)?;
            if blake3::hash(slice).as_bytes() != &locator[16..] {
                return Err(invalid());
            }
            return Record::decode(slice);
        }
        let mut b = vec![0; length as usize];
        self.tape.read_exact_at(&mut b, offset)?;
        // Check record integrity before decoding, including ancestor refs.
        if blake3::hash(&b).as_bytes() != &locator[16..] {
            return Err(invalid());
        }
        Record::decode(&b)
    }
    fn get(&mut self, k: Key) -> Result<Option<Record>> {
        let Some(locator) = self.index.get_bytes(k)? else {
            return Ok(None);
        };
        let (stored, record) = self.read_locator(locator)?;
        if stored != k {
            return Err(invalid());
        }
        Ok(Some(record))
    }
    fn insert(&mut self, k: Key, r: &Record) -> Result<()> {
        if self
            .uniform
            .is_some_and(|profile| profile != r.profile || !r.profile.inherits)
        {
            self.uniform = None;
        }
        let b = r.encode(k);
        if b.len() > MAX_RECORD {
            return Err(invalid());
        }
        let next = self.end.checked_add(b.len() as u64).ok_or_else(invalid)?;
        let count = self.count.checked_add(1).ok_or_else(invalid)?;
        let mut locator = [0; 48];
        locator[..8].copy_from_slice(&self.end.to_le_bytes());
        locator[8..16].copy_from_slice(&(b.len() as u64).to_le_bytes());
        locator[16..].copy_from_slice(blake3::hash(&b).as_bytes());
        if let Some(buf) = &mut self.tape_buffer {
            if buf.len().saturating_add(b.len()) <= RESIDENT_TAPE_LIMIT {
                buf.extend_from_slice(&b);
            } else {
                let spilled = self.tape_buffer.take().expect("checked Some");
                self.tape.write_all_at(&spilled, 0)?;
                self.tape.write_all_at(&b, self.end)?;
            }
        } else {
            self.tape.write_all_at(&b, self.end)?;
        }
        self.index.set_bytes(k, locator)?;
        self.index.set_bytes(ordinal(self.count), locator)?;
        self.end = next;
        self.count = count;
        if self.mirror.enabled.load(Ordering::Relaxed) {
            if self.tape_buffer.is_some() {
                if let Ok(mut map) = self.mirror.map.write() {
                    map.insert(k, r.clone());
                }
            } else {
                // The tape spilled during this insert: stop mirroring and
                // let readers fall back to the locked catalogue.
                self.mirror.enabled.store(false, Ordering::Relaxed);
                if let Ok(mut map) = self.mirror.map.write() {
                    map.clear();
                }
            }
        }
        Ok(())
    }
    fn collect_sealed_chain(&mut self, base: &Path, path: &Path) -> Result<(Record, Vec<Record>)> {
        bounded(base)?;
        bounded(path)?;
        bounded(&base.join(path))?;
        let mut prefix = base.to_path_buf();
        let mut parent_key = key(base);
        let base_record = self.get(parent_key)?.ok_or_else(invalid)?;
        let mut steps = Vec::new();
        for part in path.components() {
            let Component::Normal(name) = part else {
                return Err(RootedFsError::InvalidRelativePath);
            };
            prefix.push(name);
            let k = key(&prefix);
            let next = self
                .get(k)?
                .ok_or_else(|| RootedFsError::NamespaceUnqualified(prefix.clone()))?;
            if next.parent != parent_key || next.name != name {
                return Err(invalid());
            }
            steps.push(next);
            parent_key = k;
        }
        Ok((base_record, steps))
    }
    fn observed_parent_profile(&mut self, path: &Path) -> Result<DirectoryNamespace> {
        self.operation(|c| {
            if c.sealed {
                return Err(RootedFsError::NamespaceCatalogueTerminal);
            }
            bounded(path)?;
            if !c
                .get(key(path))?
                .is_some_and(|record| record.observed.is_some())
            {
                return Err(RootedFsError::NamespaceUnqualified(path.to_owned()));
            }
            Ok(c.walk(path, false)?.0.profile)
        })
    }

    fn new_parent_profile(&mut self, path: &Path) -> Result<DirectoryNamespace> {
        self.operation(|c| {
            if c.sealed {
                return Err(RootedFsError::NamespaceCatalogueTerminal);
            }
            let anchor = Arc::clone(&c.anchor);
            let (record, _) = c.walk_from_checked(
                Path::new(""),
                &anchor,
                path,
                true,
                WalkCheck::PredictAbsence,
            )?;
            Ok(record.profile)
        })
    }

    fn walk(&mut self, path: &Path, capture: bool) -> Result<(Record, Option<OwnedFd>)> {
        let anchor = Arc::clone(&self.anchor);
        self.walk_from(Path::new(""), &anchor, path, capture)
    }
    /// The base record remains original, but its held FD replaces lookup above
    /// that base after root acquisition. Below it, every original binding and
    /// profile is mandatory. At most two traversal descriptors stay live;
    /// missing suffixes never authorize adopting later-arriving directories.
    fn walk_from(
        &mut self,
        base: &Path,
        held: &OwnedFd,
        path: &Path,
        capture: bool,
    ) -> Result<(Record, Option<OwnedFd>)> {
        self.walk_from_checked(base, held, path, capture, WalkCheck::Binding)
    }
    fn walk_from_checked(
        &mut self,
        base: &Path,
        held: &OwnedFd,
        path: &Path,
        capture: bool,
        check: WalkCheck,
    ) -> Result<(Record, Option<OwnedFd>)> {
        bounded(base)?;
        bounded(path)?;
        bounded(&base.join(path))?;
        let mut prefix = base.to_path_buf();
        let mut parent_key = key(base);
        let mut record = self.get(parent_key)?.ok_or_else(invalid)?;
        record.verify(held.as_raw_fd(), &prefix)?;
        let mut fd = Some(held.try_clone()?);
        for part in path.components() {
            let Component::Normal(name) = part else {
                return Err(RootedFsError::InvalidRelativePath);
            };
            if matches!(check, WalkCheck::Literal) {
                if let Some(parent) = &fd {
                    verify_literal_name(parent.as_raw_fd(), name, &prefix.join(name))?;
                }
            }
            #[cfg(target_os = "macos")]
            if matches!(check, WalkCheck::SpellingParent) {
                let parent = fd.as_ref().ok_or_else(invalid)?;
                if super::spelling::native_spelling(parent.as_fd(), name)? != name {
                    return Err(RootedFsError::DestinationChanged(prefix.join(name)));
                }
            }
            prefix.push(name);
            let k = key(&prefix);
            let original = self.get(k)?;
            let new_record = original.is_none();
            let (next, child) = match (&fd, original) {
                (Some(parent), Some(original)) => match original.observed {
                    Some(_) => {
                        let child = open_dir_at(parent.as_raw_fd(), name)
                            .map_err(|error| observed_open_error(error, &prefix))?;
                        original.verify(child.as_raw_fd(), &prefix)?;
                        (original, Some(child))
                    }
                    None => {
                        if stat_at_optional(parent.as_raw_fd(), name)?.is_some() {
                            return Err(RootedFsError::DestinationChanged(prefix));
                        }
                        (original, None)
                    }
                },
                (None, Some(original)) if original.observed.is_none() => (original, None),
                (_, Some(_)) => return Err(invalid()),
                (Some(parent), None) if capture && !self.sealed => {
                    match open_dir_at(parent.as_raw_fd(), name) {
                        Ok(child) => (
                            Record::observed(child.as_raw_fd(), parent_key, name.to_owned())?,
                            Some(child),
                        ),
                        Err(RootedFsError::Io(e)) if e.raw_os_error() == Some(libc::ENOENT) => (
                            Record::prediction(parent_key, name.to_owned(), record.profile),
                            None,
                        ),
                        Err(e) => return Err(e),
                    }
                }
                (None, None) if capture && !self.sealed => (
                    Record::prediction(parent_key, name.to_owned(), record.profile),
                    None,
                ),
                _ => return Err(RootedFsError::NamespaceUnqualified(prefix)),
            };
            if next.parent != parent_key || next.name != name {
                return Err(invalid());
            }
            if matches!(check, WalkCheck::PredictAbsence) && next.observed.is_some() {
                return Err(RootedFsError::DestinationChanged(prefix));
            }
            if new_record {
                if next.observed.is_none() {
                    self.mount_policy
                        .validate_name(record.profile.mount, name)?;
                }
                self.mount_policy.validate(next.profile.mount, &prefix)?;
                self.insert(k, &next)?;
            }
            if matches!(check, WalkCheck::WriteParent) && child.is_none() {
                if let Some(parent) = &fd {
                    // The first mkdir will change this last existing parent,
                    // not the predicted directory addressed by the plan.
                    check_write_access(parent.as_raw_fd(), prefix.parent().ok_or_else(invalid)?)?;
                }
            }
            record = next;
            parent_key = k;
            fd = child;
        }
        if matches!(check, WalkCheck::WriteParent) {
            if let Some(parent) = &fd {
                check_write_access(parent.as_raw_fd(), &prefix)?;
            }
        }
        Ok((record, fd))
    }
    /// Native lookup determines equivalence; enumeration proves literal spelling.
    /// Parent lookups consume only this catalogue's original observations or
    /// qualified absences. They never capture/adopt a newly arriving directory.
    fn validate_backup_address(&mut self, base: &Path, held: &OwnedFd, path: &Path) -> Result<()> {
        bounded(path)?;
        let parent_path = path.parent().ok_or(RootedFsError::InvalidRelativePath)?;
        let name = path.file_name().ok_or(RootedFsError::InvalidRelativePath)?;
        let (record, parent) =
            self.walk_from_checked(base, held, parent_path, false, WalkCheck::Literal)?;
        self.mount_policy
            .validate_name(record.profile.mount, name)?;
        if let Some(parent) = parent {
            let address = base.join(path);
            let parent = parent.as_raw_fd();
            let observed = verify_literal_name(parent, name, &address)?;
            if observed.is_some_and(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFDIR) {
                let directory = open_dir_at(parent, name)?;
                if !scan::directory_is_empty(directory.as_raw_fd())
                    .map_err(std::io::Error::other)?
                {
                    return Err(RootedFsError::NonEmptyDirectoryReplacement(address));
                }
            }
        }
        Ok(())
    }

    fn record_path(&mut self, mut k: Key, mut r: Record) -> Result<PathBuf> {
        let root = key(Path::new(""));
        let mut names = Vec::new();
        let mut bytes = 0usize;
        while k != root {
            bytes = bytes
                .checked_add(r.name.as_bytes().len() + 1)
                .filter(|n| *n <= MAX_PATH)
                .ok_or_else(invalid)?;
            if r.name.is_empty() {
                return Err(invalid());
            }
            names.push(r.name);
            k = r.parent;
            r = self.get(k)?.ok_or_else(invalid)?;
        }
        let mut path = PathBuf::new();
        for name in names.into_iter().rev() {
            path.push(name);
        }
        Ok(path)
    }
    /// Snapshot the mirror as seal-ready `(key, record, path)` entries in
    /// path order, or `None` to keep the tape iteration. Every consistency
    /// check the tape loop performs implicitly (parent chains resolve in
    /// bounds, `key(path)` matches) is rechecked here before any walk, so
    /// a plan that exists walks exactly the paths the tape loop would.
    /// Native binding verification stays in `walk` either way.
    fn seal_mirror_plan(&self) -> Option<Vec<(Key, Record, PathBuf)>> {
        if !self.mirror.enabled.load(Ordering::Relaxed)
            || self.mirror.poisoned.load(Ordering::Relaxed)
        {
            return None;
        }
        let map = self.mirror.map.read().ok()?;
        if u64::try_from(map.len()).ok() != Some(self.count) {
            return None;
        }
        let root = key(Path::new(""));
        let mut entries = Vec::with_capacity(map.len());
        for (k, record) in map.iter() {
            let mut names = Vec::new();
            let mut bytes = 0usize;
            let mut cur_key = *k;
            let mut cur = record;
            while cur_key != root {
                bytes = bytes
                    .checked_add(cur.name.as_bytes().len() + 1)
                    .filter(|n| *n <= MAX_PATH)?;
                if cur.name.is_empty() {
                    return None;
                }
                names.push(cur.name.clone());
                cur_key = cur.parent;
                cur = map.get(&cur_key)?;
            }
            let mut path = PathBuf::new();
            for name in names.into_iter().rev() {
                path.push(name);
            }
            if key(&path) != *k {
                return None;
            }
            entries.push((*k, record.clone(), path));
        }
        entries.sort_by(|a, b| a.2.cmp(&b.2));
        Some(entries)
    }

    fn seal(&mut self) -> Result<()> {
        let plan = self.seal_mirror_plan();
        let result = self.operation(|c| {
            if let Some(entries) = &plan {
                // Path order puts each parent immediately before its
                // subtree, so the same deferred-tip grouping applies.
                let mut path = PathBuf::new();
                let mut tip = None;
                for (k, record, record_path) in entries {
                    if tip == Some(record.parent) {
                        if record.name.is_empty() {
                            return Err(invalid());
                        }
                        path.push(&record.name);
                        if path.as_os_str().as_bytes().len() >= MAX_PATH {
                            return Err(invalid());
                        }
                    } else {
                        if tip.is_some() {
                            c.walk(&path, false)?;
                        }
                        path = record_path.clone();
                    }
                    tip = Some(*k);
                }
                c.walk(&path, false)?;
                c.sealed = true;
                return Ok(());
            }
            // A walk verifies every prefix, including predicted absences. Defer
            // it while consecutive records extend the same chain. Discovery
            // need not be ordered: finish the chain at any other transition.
            let mut path = PathBuf::new();
            let mut tip = None;
            for n in 0..c.count {
                let locator = c.index.get_bytes(ordinal(n))?.ok_or_else(invalid)?;
                let (k, record) = c.read_locator(locator)?;
                if tip == Some(record.parent) {
                    if record.name.is_empty() {
                        return Err(invalid());
                    }
                    path.push(record.name);
                    // record_path charges one separator per component.
                    if path.as_os_str().as_bytes().len() >= MAX_PATH {
                        return Err(invalid());
                    }
                } else {
                    if tip.is_some() {
                        c.walk(&path, false)?;
                    }
                    path = c.record_path(k, record)?;
                }
                if key(&path) != k {
                    return Err(invalid());
                }
                tip = Some(k);
            }
            c.walk(&path, false)?;
            c.sealed = true;
            Ok(())
        });
        if result.is_ok() {
            self.mirror.sealed.store(true, Ordering::Relaxed);
        }
        result
    }
}

fn check_write_access(fd: RawFd, path: &Path) -> Result<()> {
    directory::require_namespace_write_access(
        fd,
        if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        },
    )
}

fn observed_open_error(error: RootedFsError, path: &Path) -> RootedFsError {
    match error {
        RootedFsError::Io(ref e) if e.kind() == std::io::ErrorKind::NotFound => {
            RootedFsError::DestinationChanged(path.to_owned())
        }
        other => other,
    }
}

impl DestinationNamespace {
    /// Batch form of `check_parent_writable`: one blocking hop and one
    /// catalogue acquisition for the whole batch, with the same per-parent
    /// planning-cache updates and first-failure error as sequential calls.
    async fn check_parents_writable(&self, parents: Vec<PathBuf>) -> NamespaceResult<()> {
        let owner = Arc::clone(&self.owner);
        let planning = Arc::clone(&self.planning_profiles);
        tokio::task::spawn_blocking(move || {
            let mut catalogue = owner.lock().map_err(|_| invalid())?;
            catalogue.operation(|catalogue| {
                let anchor = Arc::clone(&catalogue.anchor);
                for parent in &parents {
                    {
                        let cache = planning.lock().map_err(|_| invalid())?;
                        if cache.as_ref().is_some_and(|cache| {
                            cache.writable_parent.as_ref().is_some_and(|checked| {
                                checked == parent
                                    || (checked.as_os_str().is_empty()
                                        && cache.predicted.contains_key(parent))
                            })
                        }) {
                            continue;
                        }
                    }
                    catalogue.walk_from_checked(
                        Path::new(""),
                        &anchor,
                        parent,
                        true,
                        WalkCheck::WriteParent,
                    )?;
                    // This is a planning observation, not mutation authority.
                    if let Some(cache) = planning.lock().map_err(|_| invalid())?.as_mut() {
                        cache.writable_parent = Some(parent.clone());
                    }
                }
                Ok(())
            })
        })
        .await
        .map_err(|e| NamespacePreflightError::Worker(e.to_string()))?
        .map_err(namespace_error)
    }

    async fn check_parent_writable(&self, parent: PathBuf) -> NamespaceResult<()> {
        let owner = Arc::clone(&self.owner);
        let planning = Arc::clone(&self.planning_profiles);
        {
            let cache = planning.lock().map_err(|_| namespace_error(invalid()))?;
            // WriteParent checks the last existing ancestor. For a predicted
            // top-level directory this is the same root as for its mkdir.
            if cache.as_ref().is_some_and(|cache| {
                cache.writable_parent.as_ref().is_some_and(|checked| {
                    checked == &parent
                        || (checked.as_os_str().is_empty() && cache.predicted.contains_key(&parent))
                })
            }) {
                return Ok(());
            }
        }
        tokio::task::spawn_blocking(move || {
            let mut catalogue = owner.lock().map_err(|_| invalid())?;
            catalogue.operation(|catalogue| {
                let anchor = Arc::clone(&catalogue.anchor);
                catalogue.walk_from_checked(
                    Path::new(""),
                    &anchor,
                    &parent,
                    true,
                    WalkCheck::WriteParent,
                )?;
                // This is a planning observation, not mutation authority.
                if let Some(cache) = planning.lock().map_err(|_| invalid())?.as_mut() {
                    cache.writable_parent = Some(parent);
                }
                Ok(())
            })
        })
        .await
        .map_err(|e| NamespacePreflightError::Worker(e.to_string()))?
        .map_err(namespace_error)
    }

    async fn profile(&self, parent: NamespaceParent) -> NamespaceResult<DirectoryNamespace> {
        let path = match parent {
            NamespaceParent::Root => self.prefix.clone(),
            NamespaceParent::Directory(path) => self.prefix.join(path.as_path()),
        };
        {
            let profiles = self
                .planning_profiles
                .lock()
                .map_err(|_| namespace_error(invalid()))?;
            if let Some(cache) = profiles.as_ref() {
                if let Some(profile) = cache.predicted.get(&path) {
                    return Ok(*profile);
                }
                if let Some((_, profile)) = cache.recent.iter().find(|(parent, _)| parent == &path)
                {
                    return Ok(*profile);
                }
            }
        }
        // Pre-seal, an observed record's stored profile is exactly what the
        // locked path below returns without walking. The mirror holds the
        // same records scan-time discovery inserted, so a hit needs no
        // catalogue lock or blocking hop. Misses, predicted records and a
        // poisoned catalogue keep the locked path and its exact errors.
        if let Some(mirror) = &self.mirror {
            if !mirror.sealed.load(Ordering::Relaxed)
                && mirror.enabled.load(Ordering::Relaxed)
                && !mirror.poisoned.load(Ordering::Relaxed)
                && bounded(&path).is_ok()
            {
                if let Ok(map) = mirror.map.read() {
                    if let Some(record) = map.get(&key(&path)) {
                        if record.observed.is_some() {
                            return Ok(record.profile);
                        }
                    }
                }
            }
        }
        let owner = Arc::clone(&self.owner);
        let profiles = self.planning_profiles.clone();
        tokio::task::spawn_blocking(move || {
            let mut c = owner.lock().map_err(|_| invalid())?;
            let profile = c.operation(|c| {
                // Discovery already registered observed directories. Planning
                // needs their original profile, not a second walk from the root.
                // Seal still revalidates every binding before execution.
                if !c.sealed {
                    bounded(&path)?;
                    if let Some(record) = c.get(key(&path))?.filter(|r| r.observed.is_some()) {
                        return Ok(record.profile);
                    }
                }
                Ok(c.walk(&path, true)?.0.profile)
            })?;
            if let Some(cache) = profiles.lock().map_err(|_| invalid())?.as_mut() {
                if !cache.recent.iter().any(|(parent, _)| parent == &path) {
                    if cache.recent.len() == PLANNING_PROFILES {
                        cache.recent.pop_front();
                    }
                    cache.recent.push_back((path, profile));
                }
            }
            Ok(profile)
        })
        .await
        .map_err(|e| NamespacePreflightError::Worker(e.to_string()))?
        .map_err(namespace_error)
    }
}

fn output_parent(path: &RelativePath) -> NamespaceParent {
    path.parent()
        .map_or(NamespaceParent::Root, NamespaceParent::Directory)
}

impl NamespaceQualification for DestinationNamespace {
    fn wants_new_parents(&self) -> bool {
        self.prefix.as_os_str().is_empty()
    }

    fn prime_new_parents<'a>(
        &'a self,
        parents: BTreeSet<RelativePath>,
        stop: &'a crate::engine::controller::PreflightStop,
    ) -> BoxFuture<'a, NamespaceResult<()>> {
        Box::pin(async move {
            if !self.wants_new_parents() || parents.iter().any(|p| p.parent().is_some()) {
                return Ok(());
            }
            let owner = Arc::clone(&self.owner);
            let stop = stop.clone();
            let planning = Arc::clone(&self.planning_profiles);
            tokio::task::spawn_blocking(move || {
                let mut predicted = BTreeMap::new();
                let mut catalogue = owner.lock().map_err(|_| invalid())?;
                for parent in parents {
                    if stop.is_stopped() {
                        break;
                    }
                    let profile = catalogue.new_parent_profile(parent.as_path())?;
                    predicted.insert(parent.into_path_buf(), profile);
                }
                if let Some(cache) = planning.lock().map_err(|_| invalid())?.as_mut() {
                    cache.predicted = predicted;
                }
                Ok(())
            })
            .await
            .map_err(|e| NamespacePreflightError::Worker(e.to_string()))?
            .map_err(namespace_error)
        })
    }

    fn wire_qualify_new_parent(
        &self,
        parent: &RelativePath,
    ) -> BoxFuture<'_, NamespaceResult<crate::protocol::WireParentProfile>> {
        let path = self.prefix.join(parent.as_path());
        let owner = Arc::clone(&self.owner);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let mut catalogue = owner.lock().map_err(|_| invalid())?;
                let profile = catalogue.new_parent_profile(&path)?;
                Ok((profile.semantics.into(), profile.mount.into()))
            })
            .await
            .map_err(|e| NamespacePreflightError::Worker(e.to_string()))?
            .map_err(namespace_error)
        })
    }

    fn wire_qualify_observed_parent(
        &self,
        parent: &RelativePath,
    ) -> BoxFuture<'_, NamespaceResult<crate::protocol::WireParentProfile>> {
        let path = self.prefix.join(parent.as_path());
        let owner = Arc::clone(&self.owner);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let mut catalogue = owner.lock().map_err(|_| invalid())?;
                let profile = catalogue.observed_parent_profile(&path)?;
                Ok((profile.semantics.into(), profile.mount.into()))
            })
            .await
            .map_err(|e| NamespacePreflightError::Worker(e.to_string()))?
            .map_err(namespace_error)
        })
    }

    #[cfg(target_os = "macos")]
    fn checks_tree_spelling(&self) -> bool {
        // This is an optional APFS-root capability, not a proof used for a
        // mutation. Each candidate still qualifies its actual held parent.
        self.owner.lock().is_ok_and(|root| {
            root.healthy && crate::fs_util::namespace::is_apfs(root.anchor.as_fd()).unwrap_or(false)
        })
    }

    #[cfg(target_os = "macos")]
    fn lookup_tree_spelling<'a>(
        &'a self,
        path: &'a RelativePath,
    ) -> BoxFuture<'a, NamespaceResult<Option<crate::engine::namespace::SpellingLookup>>> {
        let logical = path.clone();
        let path = self.prefix.join(path.as_path());
        let owner = Arc::clone(&self.owner);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let mut catalogue = owner.lock().map_err(|_| invalid())?;
                catalogue.operation(|c| {
                    let parent = path.parent().ok_or_else(invalid)?;
                    let Some(original) = c.get(key(parent))? else {
                        // A protected or out-of-scope parent was not scanned.
                        // Do not adopt it by looking up its spelling now.
                        return Ok(None);
                    };
                    if original.observed.is_none() || original.profile.semantics.is_byte_exact() {
                        return Ok(None);
                    }
                    let (_, held) = c.walk(parent, false)?;
                    let held = held.ok_or_else(invalid)?;
                    let name = path.file_name().ok_or_else(invalid)?;
                    let Some(stat) = stat_at_optional(held.as_raw_fd(), name)? else {
                        return Ok(None);
                    };
                    if !crate::fs_util::namespace::is_apfs(held.as_fd())? {
                        return Ok(None);
                    }
                    let identity = identity_from_stat(&stat)
                        .ok_or_else(|| RootedFsError::DestinationChanged(path.clone()))?;
                    let name = super::spelling::native_spelling(held.as_fd(), name)?;
                    let relative_parent = logical.as_path().parent().ok_or_else(invalid)?;
                    let observed = RelativePath::new(relative_parent.join(name))
                        .map_err(|_| RootedFsError::InvalidRelativePath)?;
                    Ok(Some(crate::engine::namespace::SpellingLookup {
                        observed,
                        identity,
                    }))
                })
            })
            .await
            .map_err(|e| NamespacePreflightError::Worker(e.to_string()))?
            .map_err(namespace_error)
        })
    }

    #[cfg(target_os = "macos")]
    fn prove_tree_spelling<'a>(
        &'a self,
        old: &'a RelativePath,
        desired: &'a RelativePath,
        expected: EntryIdentity,
    ) -> BoxFuture<'a, NamespaceResult<()>> {
        let observed = self.prefix.join(old.as_path());
        let desired = self.prefix.join(desired.as_path());
        let owner = Arc::clone(&self.owner);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let mut catalogue = owner.lock().map_err(|_| invalid())?;
                catalogue.operation(|c| {
                    let (parent, old_name, desired_name) = spelling_names(&observed, &desired)?;
                    let anchor = Arc::clone(&c.anchor);
                    let (record, held) = c.walk_from_checked(
                        Path::new(""),
                        &anchor,
                        parent,
                        false,
                        WalkCheck::SpellingParent,
                    )?;
                    let held = held.ok_or_else(invalid)?;
                    qualify_spelling_pair(held.as_fd(), record.profile, old_name, desired_name)?;
                    super::spelling::prove_native_spelling(
                        held.as_fd(),
                        old_name,
                        desired_name,
                        expected,
                    )?;
                    record.verify(held.as_raw_fd(), parent)
                })
            })
            .await
            .map_err(|e| NamespacePreflightError::Worker(e.to_string()))?
            .map_err(namespace_error)
        })
    }

    fn uniform_wire_mount(&self) -> Option<crate::protocol::WireMountCapabilities> {
        let catalogue = self.owner.lock().ok()?;
        catalogue
            .healthy
            .then_some(catalogue.uniform)
            .flatten()
            .map(|p| p.mount.into())
    }

    fn wire_mount(
        &self,
        parent: NamespaceParent,
    ) -> BoxFuture<'_, NamespaceResult<crate::protocol::WireMountCapabilities>> {
        Box::pin(async move { Ok(self.profile(parent).await?.mount.into()) })
    }

    fn uniform_semantics(&self) -> Option<NamespaceSemantics> {
        let c = self.owner.lock().ok()?;
        c.healthy
            .then_some(c.uniform)
            .flatten()
            .map(|p| p.semantics)
    }

    fn qualify(
        &self,
        parent: NamespaceParent,
    ) -> BoxFuture<'_, NamespaceResult<NamespaceSemantics>> {
        Box::pin(async move { Ok(self.profile(parent).await?.semantics) })
    }

    fn destination_mtime<'a>(
        &'a self,
        path: &'a RelativePath,
    ) -> BoxFuture<'a, NamespaceResult<crate::engine::planner::DestinationMtime>> {
        Box::pin(async move {
            let mount = self.profile(output_parent(path)).await?.mount;
            Ok(crate::engine::planner::DestinationMtime {
                seconds: u64::from(mount.mtime_granularity_secs),
                nanoseconds: mount.mtime_granularity_nanos(),
            })
        })
    }

    fn qualify_copied_root_create(&self) -> BoxFuture<'_, NamespaceResult<()>> {
        Box::pin(async move {
            if self.pending_copied_root {
                self.check_parent_writable(self.prefix.clone()).await?;
            }
            Ok(())
        })
    }

    fn qualify_namespace_write<'a>(
        &'a self,
        path: &'a RelativePath,
    ) -> BoxFuture<'a, NamespaceResult<()>> {
        Box::pin(async move {
            let parent = match path.parent() {
                Some(parent) => self.prefix.join(parent.as_path()),
                None => self.prefix.clone(),
            };
            self.check_parent_writable(parent).await
        })
    }

    fn qualify_namespace_writes<'a>(
        &'a self,
        paths: &'a [RelativePath],
    ) -> BoxFuture<'a, NamespaceResult<()>> {
        Box::pin(async move {
            let parents = paths
                .iter()
                .map(|path| match path.parent() {
                    Some(parent) => self.prefix.join(parent.as_path()),
                    None => self.prefix.clone(),
                })
                .collect();
            self.check_parents_writable(parents).await
        })
    }

    fn qualify_directory_replacement<'a>(
        &'a self,
        path: &'a RelativePath,
    ) -> BoxFuture<'a, NamespaceResult<()>> {
        Box::pin(async move {
            if !self
                .profile(output_parent(path))
                .await?
                .mount
                .supports_old_preserving_exchange
            {
                return Err(namespace_error(RootedFsError::MountExchangeUnsupported(
                    path.as_path().to_owned(),
                )));
            }
            Ok(())
        })
    }

    fn qualify_output<'a>(
        &'a self,
        path: &'a RelativePath,
        kind: EntryKind,
        size: u64,
    ) -> BoxFuture<'a, NamespaceResult<()>> {
        Box::pin(async move {
            let mount = self.profile(output_parent(path)).await?.mount;
            self.mount_policy.validate_output(mount, path, kind, size)?;
            Ok(())
        })
    }
    fn validate_delete_backup<'a>(
        &'a self,
        output: &'a RelativePath,
        main: &'a dyn NamespaceQualification,
        input: &'a crate::engine::delete_plan::DeleteAction,
    ) -> BoxFuture<'a, NamespaceResult<()>> {
        Box::pin(async move {
            let parent = output
                .parent()
                .map_or(NamespaceParent::Root, NamespaceParent::Directory);
            let mount = self.profile(parent).await?.mount;
            if mount.max_file_size.is_some() {
                mount.validate_size(output.as_path(), main.backup_input_size(input).await?)?;
            }
            Ok(())
        })
    }

    fn backup_input_size<'a>(
        &'a self,
        input: &'a crate::engine::delete_plan::DeleteAction,
    ) -> BoxFuture<'a, NamespaceResult<u64>> {
        let path = self.prefix.join(input.path.as_path());
        let this = self.clone();
        let identity = input.identity;
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let mut c = this.owner.lock().map_err(|_| invalid())?;
                c.operation(|c| {
                    let parent = path.parent().ok_or_else(invalid)?;
                    let name = path.file_name().ok_or_else(invalid)?;
                    let (record, fd) = c.walk(parent, false)?;
                    let fd = fd.ok_or_else(invalid)?;
                    let stat = stat_at_no_follow(fd.as_raw_fd(), name)?;
                    if stat.st_mode & libc::S_IFMT != libc::S_IFREG
                        || identity.is_none()
                        || identity_from_stat(&stat) != identity
                    {
                        return Err(backup::appledouble_conflict(
                            &path,
                            RootedFsError::DestinationChanged(path.clone()),
                            || Ok(record.profile.mount),
                        ));
                    }
                    u64::try_from(stat.st_size).map_err(|error| std::io::Error::other(error).into())
                })
            })
            .await
            .map_err(|error| NamespacePreflightError::Worker(error.to_string()))?
            .map_err(namespace_error)
        })
    }

    fn validate_backup_address(&self, path: RelativePath) -> BoxFuture<'_, NamespaceResult<()>> {
        let this = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let mut c = this.owner.lock().map_err(|_| invalid())?;
                c.operation(|c| {
                    let anchor = Arc::clone(&c.anchor);
                    c.validate_backup_address(
                        Path::new(""),
                        &anchor,
                        &this.prefix.join(path.as_path()),
                    )
                })
            })
            .await
            .map_err(|e| NamespacePreflightError::Worker(e.to_string()))?
            .map_err(namespace_error)
        })
    }

    fn seal(&self) -> BoxFuture<'_, NamespaceResult<()>> {
        let this = self.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                this.planning_profiles.lock().map_err(|_| invalid())?.take();
                this.owner.lock().map_err(|_| invalid())?.seal()
            })
            .await
            .map_err(|e| NamespacePreflightError::Worker(e.to_string()))?
            .map_err(namespace_error)
        })
    }
}
fn namespace_error(e: RootedFsError) -> NamespacePreflightError {
    NamespacePreflightError::Io(std::io::Error::other(e))
}

/// Always drain the bounded stream: an I/O error after the matching name
/// remains a failed mandatory native read, not a successful spelling proof.
fn verify_literal_name(parent: RawFd, name: &OsStr, path: &Path) -> Result<Option<libc::stat>> {
    let Some(observed) = stat_at_optional(parent, name)? else {
        return Ok(None);
    };
    let mut exact = false;
    for entry in crate::fs_util::directory_stream::DirectoryStream::open(parent)? {
        exact |= entry?.as_bytes() == name.as_bytes();
    }
    if !exact {
        return Err(RootedFsError::BackupAddressAlias(path.to_path_buf()));
    }
    Ok(Some(observed))
}

enum SealedWalk {
    Open,
    VerifyHeld(RawFd),
}

fn walk_sealed_chain(
    base: &Path,
    held: &OwnedFd,
    base_record: &Record,
    steps: &[Record],
    target: SealedWalk,
) -> Result<Option<OwnedFd>> {
    #[cfg(target_os = "linux")]
    let fixed_mode_fuse = base_record.try_verify_fixed_mode_fuse(held.as_fd(), base)?;
    #[cfg(not(target_os = "linux"))]
    let fixed_mode_fuse = false;
    if !fixed_mode_fuse {
        base_record.verify(held.as_raw_fd(), base)?;
    }
    let need_fd = matches!(target, SealedWalk::Open);
    let mut current_fd: Option<OwnedFd> = None;
    let mut present = true;
    let mut prefix = base.to_path_buf();
    for (i, original) in steps.iter().enumerate() {
        let name = &original.name;
        prefix.push(name);
        match (present, original.observed) {
            (true, Some(_)) => {
                let parent_raw = current_fd
                    .as_ref()
                    .map_or(held.as_raw_fd(), |fd| fd.as_raw_fd());
                // Only an observation can use O_PATH; a returned directory
                // must still support regular reads and operations on its FD.
                let binding_only = fixed_mode_fuse && (!need_fd || i + 1 < steps.len());
                current_fd =
                    Some(original.open_verified(parent_raw, name, &prefix, binding_only)?);
            }
            (true, None) => {
                let parent_raw = current_fd
                    .as_ref()
                    .map_or(held.as_raw_fd(), |fd| fd.as_raw_fd());
                if stat_at_optional(parent_raw, name)?.is_some() {
                    return Err(RootedFsError::DestinationChanged(prefix));
                }
                current_fd = None;
                present = false;
            }
            (false, None) => {}
            (false, Some(_)) => return Err(invalid()),
        }
    }
    match target {
        SealedWalk::Open if present => Ok(Some(match current_fd {
            Some(fd) => fd,
            None => held.try_clone()?,
        })),
        SealedWalk::Open => Ok(None),
        SealedWalk::VerifyHeld(effect) => {
            if !(steps.is_empty() && effect == held.as_raw_fd()) {
                steps
                    .last()
                    .unwrap_or(base_record)
                    .verify(effect, &prefix)?;
            }
            Ok(None)
        }
    }
}

fn poison_catalogue(owner: &Shared) {
    if let Ok(mut c) = owner.lock() {
        c.healthy = false;
        c.mirror.poisoned.store(true, Ordering::Relaxed);
    }
}

pub(super) enum QualifiedDirectory {
    Unsealed,
    PredictedAbsent,
    Open(OwnedFd),
}

#[cfg(target_os = "macos")]
fn spelling_names<'a>(
    old: &'a Path,
    desired: &'a Path,
) -> Result<(&'a Path, &'a OsStr, &'a OsStr)> {
    let parent = old.parent().ok_or(RootedFsError::InvalidRelativePath)?;
    if desired.parent() != Some(parent) {
        return Err(RootedFsError::InvalidRelativePath);
    }
    Ok((
        parent,
        old.file_name().ok_or(RootedFsError::InvalidRelativePath)?,
        desired
            .file_name()
            .ok_or(RootedFsError::InvalidRelativePath)?,
    ))
}

#[cfg(target_os = "macos")]
fn qualify_spelling_pair(
    parent: BorrowedFd<'_>,
    profile: DirectoryNamespace,
    old: &OsStr,
    desired: &OsStr,
) -> Result<()> {
    if profile.mount.enforces_private_permissions && crate::fs_util::namespace::is_apfs(parent)? {
        return Ok(());
    }
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, format!(
        "unqualified native spelling change {old:?} -> {desired:?}; only qualified APFS aliases are supported"
    )).into())
}
impl RootedFs {
    #[cfg(target_os = "macos")]
    pub(crate) fn respell_file_blocking(
        &self,
        old: &RelativePath,
        desired: &RelativePath,
        expected: EntryIdentity,
        verify_source: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.require_namespace_sealed()?;
        self.verify_root_path_blocking()?;
        let (parent, old_name, desired_name) = spelling_names(old.as_path(), desired.as_path())?;
        let gate = self
            .namespace_creation_gate()?
            .ok_or(RootedFsError::NamespaceUnsealed)?;
        let _gate = gate.write().map_err(|_| invalid())?;
        let owner = self
            .destination_namespace
            .as_ref()
            .ok_or(RootedFsError::NamespaceUnsealed)?;
        let walk_parent = || {
            let mut c = owner.lock().map_err(|_| invalid())?;
            c.operation(|c| {
                c.walk_from_checked(
                    &self.namespace_prefix,
                    &self.root_fd,
                    parent,
                    false,
                    WalkCheck::SpellingParent,
                )
            })
        };
        let (record, held) = walk_parent()?;
        let held = held.ok_or(RootedFsError::NamespaceUnsealed)?;
        qualify_spelling_pair(held.as_fd(), record.profile, old_name, desired_name)?;
        let verify_parent = || {
            let (record, _) = walk_parent()?;
            record.verify(held.as_raw_fd(), parent)
        };
        super::spelling::respell_native(held.as_fd(), old_name, desired_name, expected, || {
            verify_parent()?;
            verify_source()?;
            self.admit_mutation_blocking()
        })?;
        verify_parent()
            .and_then(|()| self.verify_root_path_blocking())
            .map_err(|e| RootedFsError::NamespaceMutationUncertain {
                operation: "native respelling (after rename)",
                path: desired.as_path().to_path_buf(),
                source: std::io::Error::other(e),
            })
    }

    pub(super) fn destination_mount(fd: &impl AsFd) -> Result<MountCapabilities> {
        Ok(mount_capabilities(fd.as_fd())?)
    }

    pub(super) fn mount_for_fd(fd: RawFd) -> Result<MountCapabilities> {
        // SAFETY: callers hold this descriptor for the synchronous query.
        Ok(mount_capabilities(unsafe { BorrowedFd::borrow_raw(fd) })?)
    }

    /// The caller resolved the qualified parent once and verified its named
    /// child against this held FD. Require the child's own original profile
    /// without walking that same parent chain again.
    /// Sealed all-observed chain from the mirror, matching
    /// `Catalogue::collect_sealed_chain` record-for-record. `None` means
    /// the caller must take the locked path (unsealed, disabled, any
    /// predicted or missing step, or any inconsistency).
    fn mirror_sealed_chain(
        &self,
        base: &Path,
        path: &Path,
    ) -> Option<Result<(Record, Vec<Record>)>> {
        let mirror = self.destination_mirror.as_ref()?;
        if mirror.poisoned.load(Ordering::Relaxed) {
            return Some(Err(invalid()));
        }
        if !mirror.sealed.load(Ordering::Relaxed) || !mirror.enabled.load(Ordering::Relaxed) {
            return None;
        }
        bounded(base).ok()?;
        bounded(path).ok()?;
        bounded(&base.join(path)).ok()?;
        let map = mirror.map.read().ok()?;
        let mut prefix = base.to_path_buf();
        let mut parent_key = key(base);
        let base_record = map.get(&parent_key)?.clone();
        base_record.observed?;
        let mut steps = Vec::new();
        for part in path.components() {
            let Component::Normal(name) = part else {
                return None;
            };
            prefix.push(name);
            let k = key(&prefix);
            let next = map.get(&k)?;
            if next.parent != parent_key || next.name != name || next.observed.is_none() {
                return None;
            }
            steps.push(next.clone());
            parent_key = k;
        }
        Some(Ok((base_record, steps)))
    }

    /// Sealed observed child record from the mirror. `None` falls back to
    /// the locked path.
    fn mirror_child_record(&self, path: &Path) -> Option<Result<Record>> {
        let mirror = self.destination_mirror.as_ref()?;
        if !mirror.sealed.load(Ordering::Relaxed) || !mirror.enabled.load(Ordering::Relaxed) {
            return None;
        }
        if mirror.poisoned.load(Ordering::Relaxed) {
            return Some(Err(invalid()));
        }
        let map = mirror.map.read().ok()?;
        let record = map.get(&key(path))?.clone();
        record.observed?;
        Some(Ok(record))
    }

    pub(super) fn verify_namespace_child(&self, path: &Path, child: RawFd) -> Result<()> {
        let Some(owner) = &self.destination_namespace else {
            return Ok(());
        };
        let path = self.namespace_prefix.join(path);
        if let Some(record) = self.mirror_child_record(&path) {
            return record?.verify(child, &path);
        }
        let mut c = owner.lock().map_err(|_| invalid())?;
        if !c.sealed {
            return Ok(());
        }
        c.operation(|c| {
            c.get(key(&path))?
                .ok_or_else(|| RootedFsError::NamespaceUnqualified(path.clone()))?
                .verify(child, &path)
        })
    }

    /// Capture scan-time directories from the FD inspected by discovery.
    /// No extra tree walk or descriptors; seal retains the original authority.
    pub(super) fn observe_namespace_directory(&self, path: &Path, fd: RawFd) -> Result<()> {
        let Some(owner) = &self.destination_namespace else {
            return Ok(());
        };
        let path = self.namespace_prefix.join(path);
        let mut c = owner.lock().map_err(|_| invalid())?;
        if c.sealed {
            return Ok(());
        }
        c.operation(|c| {
            let k = key(&path);
            if let Some(original) = c.get(k)? {
                return original.verify(fd, &path);
            }
            let parent = path.parent().ok_or_else(invalid)?;
            if c.get(key(parent))?.is_none() {
                return Err(invalid());
            }
            let name = path.file_name().ok_or_else(invalid)?.to_owned();
            let record = Record::observed(fd, key(parent), name)?;
            c.mount_policy.validate(record.profile.mount, &path)?;
            c.insert(k, &record)
        })
    }

    /// The profiles are from the original scan observations, not new path
    /// lookups. They are planning data only; seal still re-verifies custody.
    pub(crate) fn original_scan_profiles_blocking(
        &self,
        directories: &[RelativePath],
    ) -> Result<Vec<crate::protocol::WireParentProfile>> {
        let paths: Vec<PathBuf> = std::iter::once(self.namespace_prefix.clone())
            .chain(
                directories
                    .iter()
                    .map(|path| self.namespace_prefix.join(path.as_path())),
            )
            .collect();
        // Scan-time discovery inserted these observed records before the
        // profile trailer is requested, so the mirror can usually answer
        // without the catalogue lock. A sealed or poisoned catalogue and
        // any miss keep the locked path and its exact errors.
        if let Some(mirror) = &self.destination_mirror {
            if mirror.enabled.load(Ordering::Relaxed)
                && !mirror.poisoned.load(Ordering::Relaxed)
                && !mirror.sealed.load(Ordering::Relaxed)
            {
                if let Ok(map) = mirror.map.read() {
                    let mut profiles = Vec::with_capacity(paths.len());
                    let mut hit = true;
                    for path in &paths {
                        match map.get(&key(path)).filter(|r| r.observed.is_some()) {
                            Some(record) => profiles.push((
                                record.profile.semantics.into(),
                                record.profile.mount.into(),
                            )),
                            None => {
                                hit = false;
                                break;
                            }
                        }
                    }
                    if hit {
                        return Ok(profiles);
                    }
                }
            }
        }
        let owner = self.destination_namespace.as_ref().ok_or_else(invalid)?;
        let mut catalogue = owner.lock().map_err(|_| invalid())?;
        catalogue.operation(|c| {
            if c.sealed {
                return Err(RootedFsError::NamespaceCatalogueTerminal);
            }
            paths
                .iter()
                .map(|path| {
                    let record = c
                        .get(key(path))?
                        .filter(|record| record.observed.is_some())
                        .ok_or_else(|| RootedFsError::NamespaceUnqualified(path.clone()))?;
                    Ok((record.profile.semantics.into(), record.profile.mount.into()))
                })
                .collect()
        })
    }

    pub(super) fn verify_backup_address_blocking(&self, path: &Path) -> Result<()> {
        self.require_namespace_sealed()?;
        let owner = self
            .destination_namespace
            .as_ref()
            .ok_or_else(|| RootedFsError::NamespaceUnqualified(path.to_path_buf()))?;
        let mut c = owner.lock().map_err(|_| invalid())?;
        c.operation(|c| c.validate_backup_address(&self.namespace_prefix, &self.root_fd, path))
    }

    /// Bind only the returned authority to a fresh run. The controller/server
    /// must join previous execution before using it; retained clones and proofs
    /// are not execution ownership and continue to carry their original run.
    pub async fn with_namespace_qualification(self) -> Result<(Self, DestinationNamespace)> {
        self.with_namespace_prefix(PathBuf::new()).await
    }

    pub(super) async fn with_namespace_prefix(
        mut self,
        prefix: PathBuf,
    ) -> Result<(Self, DestinationNamespace)> {
        tokio::task::spawn_blocking(move || {
            bounded(&prefix)?;
            // A fresh owner starts at the same held root, never its configured
            // spelling. Pending preflight still predicts from its held ancestor;
            // acquisition retains that owner's records and prefix. Old clones
            // keep their old mapping, while local callers enforce path continuity.
            // Normal agents repeatedly read this catalogue during execution.
            // Use the local path's bounded buffers; constrained agents still
            // use disk, and both buffers spill at their existing limits.
            let buffer_small = self.verify_destination_address
                || (matches!(self.mutation_admission, RootedMutationAdmission::Session(_))
                    && crate::resource::ProcessProfile::current()
                        == crate::resource::ProcessProfile::Normal);
            let mut c = Catalogue::new(
                Arc::clone(&self.root_fd),
                buffer_small,
                self.mount_policy,
                &self.root_path,
            )?;
            c.operation(|c| c.walk(&prefix, true).map(|_| ()))?;
            self.namespace_prefix = PathBuf::new();
            let mirror = Arc::clone(&c.mirror);
            let owner = Arc::new(Mutex::new(c));
            self.destination_namespace = Some(Arc::clone(&owner));
            self.destination_mirror = Some(Arc::clone(&mirror));
            self.namespace_qualification_required = true;
            let planning_profiles = Arc::new(Mutex::new(Some(PlanningProfiles::default())));
            let mount_policy = self.mount_policy;
            Ok((
                self,
                DestinationNamespace {
                    owner,
                    prefix,
                    mount_policy,
                    pending_copied_root: false,
                    planning_profiles,
                    mirror: Some(mirror),
                },
            ))
        })
        .await
        .map_err(|e| RootedFsError::Worker(e.to_string()))?
    }

    pub(super) fn namespace_creation_gate(&self) -> Result<Option<Arc<RwLock<()>>>> {
        self.destination_namespace
            .as_ref()
            .map(|owner| {
                owner
                    .lock()
                    .map(|catalogue| Arc::clone(&catalogue.creation))
                    .map_err(|_| invalid())
            })
            .transpose()
    }

    pub(super) fn require_namespace_sealed(&self) -> Result<()> {
        if self.destination_namespace.is_some() {
            if let Some(mirror) = &self.destination_mirror {
                if mirror.poisoned.load(Ordering::Relaxed) {
                    return Err(invalid());
                }
                if mirror.sealed.load(Ordering::Relaxed) {
                    return Ok(());
                }
            }
        }
        if let Some(owner) = &self.destination_namespace {
            let c = owner.lock().map_err(|_| invalid())?;
            if !c.healthy {
                return Err(invalid());
            }
            if !c.sealed {
                return Err(RootedFsError::NamespaceUnsealed);
            }
        } else if self.namespace_qualification_required {
            return Err(RootedFsError::NamespaceUnsealed);
        }
        Ok(())
    }
    /// Snapshot the parent chain before choosing shared mkdir admission.
    /// Observed records never go back to predictions. The native walk after
    /// admission still has to prove the names, identity and profiles.
    pub(super) fn mkdir_parent_is_observed(&self, path: &Path) -> Result<bool> {
        let Some(owner) = &self.destination_namespace else {
            return Ok(false);
        };
        if let Some(chain) = self.mirror_sealed_chain(&self.namespace_prefix, path) {
            let (base, steps) = chain?;
            return Ok(base.observed.is_some() && steps.iter().all(|step| step.observed.is_some()));
        }
        let mut c = owner.lock().map_err(|_| invalid())?;
        c.operation(|c| {
            let (base, steps) = c.collect_sealed_chain(&self.namespace_prefix, path)?;
            Ok(base.observed.is_some() && steps.iter().all(|step| step.observed.is_some()))
        })
    }

    /// On a sealed run the namespace walk opens and validates the exact
    /// parent the effect will use. Do not open a second unchecked cursor.
    pub(super) fn open_qualified_namespace_directory(
        &self,
        path: &Path,
    ) -> Result<Option<OwnedFd>> {
        match self.resolve_qualified_namespace_directory(path)? {
            QualifiedDirectory::Open(directory) => Ok(Some(directory)),
            QualifiedDirectory::Unsealed => Ok(None),
            QualifiedDirectory::PredictedAbsent => {
                Err(std::io::Error::from(std::io::ErrorKind::NotFound).into())
            }
        }
    }

    pub(super) fn resolve_qualified_namespace_directory(
        &self,
        path: &Path,
    ) -> Result<QualifiedDirectory> {
        self.resolve_qualified_namespace_directory_inner(path, true)
    }

    /// Resolve a parent directory for local staging without holding the
    /// directory-creation gate when the parent chain is already observed.
    pub(super) fn resolve_local_staging_parent_blocking(
        &self,
        path: &Path,
    ) -> Result<QualifiedDirectory> {
        let Some(owner) = &self.destination_namespace else {
            return Ok(QualifiedDirectory::Unsealed);
        };
        let (chain, creation_gate) = {
            let mut c = owner.lock().map_err(|_| invalid())?;
            if !c.healthy {
                return Err(invalid());
            }
            if !c.sealed {
                return Ok(QualifiedDirectory::Unsealed);
            }
            let (base_record, steps) =
                c.operation(|c| c.collect_sealed_chain(&self.namespace_prefix, path))?;
            let all_observed = base_record.observed.is_some()
                && steps.iter().all(|record| record.observed.is_some());
            if all_observed {
                (Some((base_record, steps)), None)
            } else {
                (None, Some(Arc::clone(&c.creation)))
            }
        };
        if let Some((base_record, steps)) = chain {
            let directory = match walk_sealed_chain(
                &self.namespace_prefix,
                &self.root_fd,
                &base_record,
                &steps,
                SealedWalk::Open,
            ) {
                Ok(resolved) => resolved,
                Err(error) => {
                    poison_catalogue(owner);
                    return Err(error);
                }
            };
            return Ok(match directory {
                Some(directory) => QualifiedDirectory::Open(directory),
                None => QualifiedDirectory::PredictedAbsent,
            });
        }
        // A concurrent owned mkdir may still be advancing a predicted-absent
        // ancestor; synchronize on the creation gate before re-reading it.
        let gate = creation_gate.expect("predicted-absent chain returns creation gate");
        let _creation = gate.write().map_err(|_| invalid())?;
        self.resolve_qualified_namespace_directory_inner(path, false)
    }

    fn resolve_qualified_namespace_directory_inner(
        &self,
        path: &Path,
        verify_root: bool,
    ) -> Result<QualifiedDirectory> {
        if verify_root && self.verify_destination_address {
            self.verify_root_path_blocking()?;
        }
        let Some(owner) = &self.destination_namespace else {
            return Ok(QualifiedDirectory::Unsealed);
        };
        let (base_record, steps) = match self.mirror_sealed_chain(&self.namespace_prefix, path) {
            Some(chain) => chain?,
            None => {
                let mut c = owner.lock().map_err(|_| invalid())?;
                if !c.healthy {
                    return Err(invalid());
                }
                if !c.sealed {
                    return Ok(QualifiedDirectory::Unsealed);
                }
                c.operation(|c| c.collect_sealed_chain(&self.namespace_prefix, path))?
            }
        };
        let directory = match walk_sealed_chain(
            &self.namespace_prefix,
            &self.root_fd,
            &base_record,
            &steps,
            SealedWalk::Open,
        ) {
            Ok(resolved) => resolved,
            Err(error) => {
                poison_catalogue(owner);
                return Err(error);
            }
        };
        Ok(match directory {
            Some(directory) => QualifiedDirectory::Open(directory),
            None => QualifiedDirectory::PredictedAbsent,
        })
    }

    /// Verify original ancestry and the exact held FD in one sealed walk.
    /// `false` means no sealed catalogue was available to prove the binding.
    pub(super) fn verify_qualified_namespace_directory(
        &self,
        path: &Path,
        held: RawFd,
    ) -> Result<bool> {
        if self.verify_destination_address {
            self.verify_root_path_blocking()?;
        }
        if let Some(owner) = &self.destination_namespace {
            let (base_record, steps) = match self.mirror_sealed_chain(&self.namespace_prefix, path)
            {
                Some(chain) => chain?,
                None => {
                    let mut c = owner.lock().map_err(|_| invalid())?;
                    if !c.healthy {
                        return Err(invalid());
                    }
                    if !c.sealed {
                        return Ok(false); // Read-only scan before qualification.
                    }
                    c.operation(|c| c.collect_sealed_chain(&self.namespace_prefix, path))?
                }
            };
            if let Err(error) = walk_sealed_chain(
                &self.namespace_prefix,
                &self.root_fd,
                &base_record,
                &steps,
                SealedWalk::VerifyHeld(held),
            ) {
                poison_catalogue(owner);
                return Err(error);
            }
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn verify_namespace_directory(&self, path: &Path, held: RawFd) -> Result<()> {
        self.verify_qualified_namespace_directory(path, held)
            .map(|_| ())
    }

    pub(super) fn namespace_predicts_absent(&self, path: &Path, parent: RawFd) -> Result<bool> {
        self.require_namespace_sealed()?;
        let Some(owner) = &self.destination_namespace else {
            return Ok(false);
        };
        let mut c = owner.lock().map_err(|_| invalid())?;
        c.operation(|c| {
            let (record, _) = c.walk_from(&self.namespace_prefix, &self.root_fd, path, false)?;
            let parent_path = path.parent().ok_or_else(invalid)?;
            // A scoped mkdir walks the leaf from the caller's very same held
            // parent. That walk already checked the original parent profile.
            if !parent_path.as_os_str().is_empty() || parent != self.root_fd.as_raw_fd() {
                let (original, _) =
                    c.walk_from(&self.namespace_prefix, &self.root_fd, parent_path, false)?;
                original.verify(parent, &self.namespace_prefix.join(parent_path))?;
            }
            Ok(record.observed.is_none())
        })
    }
    pub(super) fn advance_namespace_directory(
        &self,
        path: &Path,
        parent: RawFd,
        child: RawFd,
    ) -> Result<()> {
        let Some(owner) = &self.destination_namespace else {
            return Ok(());
        };
        let parent_path = path.parent().ok_or_else(invalid)?;
        let path = self.namespace_prefix.join(path);
        let mut c = owner.lock().map_err(|_| invalid())?;
        c.operation(|c| {
            let original = c.get(key(&path))?.ok_or_else(invalid)?;
            if original.observed.is_some() {
                return Err(RootedFsError::DestinationChanged(path.clone()));
            }
            let (parent_record, _) =
                c.walk_from(&self.namespace_prefix, &self.root_fd, parent_path, false)?;
            if !parent_path.as_os_str().is_empty() || parent != self.root_fd.as_raw_fd() {
                parent_record.verify(parent, &self.namespace_prefix.join(parent_path))?;
            }
            let observed = Record::observed(child, original.parent, original.name.clone())?;
            c.mount_policy.validate(observed.profile.mount, &path)?;
            let named = stat_at_optional(parent, &original.name)?.ok_or_else(invalid)?;
            if observed.observed != Some((named.st_dev as u64, named.st_ino as u64))
                || named.st_mode & libc::S_IFMT != libc::S_IFDIR
            {
                return Err(RootedFsError::DestinationChanged(path.clone()));
            }
            // Unknown prediction was collision-checked conservatively. Qualified
            // inheritance must match both filesystem facts and the native axes.
            if original.profile.mount != observed.profile.mount
                || (original.profile.inherits && original.profile != observed.profile)
            {
                return Err(RootedFsError::DestinationChanged(path.clone()));
            }
            c.insert(key(&path), &observed)
        })
    }
}

#[cfg(test)]
mod backup_address_tests;
#[cfg(test)]
mod tests;
