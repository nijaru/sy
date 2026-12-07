//! Phase-owned directory descriptors. A retained descriptor is authority only
//! while its original no-follow name edges still bind it beneath the root.
use super::*;
use crate::fs_util::namespace::{qualify_directory, DirectoryUse};
use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex;

const MAX_DIR_PINS: usize = 32;

pub(crate) struct DirPinCache {
    entries: Mutex<VecDeque<Arc<DirPin>>>,
    used: Arc<AtomicUsize>,
    limit: usize,
}

struct PinSlot(Arc<AtomicUsize>);

impl Drop for PinSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) struct DirPin {
    fd: Arc<OwnedFd>,
    // Each descendant holds its ancestry, including pins evicted from the
    // lookup table. Slots count those descriptors until the last user drops.
    parent: Option<Arc<Self>>,
    root: Arc<OwnedFd>,
    path: RelativePath,
    identity: libc::stat,
    #[cfg(target_os = "linux")]
    mount_id: u64,
    requalify: bool,
    source: bool,
    _slot: PinSlot,
}

impl DirPin {
    pub(super) fn verify(&self, rooted: &RootedFs) -> Result<()> {
        if let Some(parent) = &self.parent {
            parent.verify(rooted)?;
        }
        let parent = self
            .parent
            .as_ref()
            .map_or(self.root.as_raw_fd(), |pin| pin.raw());
        let name = self
            .path
            .as_path()
            .file_name()
            .ok_or(RootedFsError::InvalidRelativePath)?;
        if !self.matches_named(parent, name)? {
            return Err(RootedFsError::DestinationChanged(
                self.path.as_path().to_owned(),
            ));
        }
        if self.requalify {
            rooted.verify_namespace_child(self.path.as_path(), self.raw())?;
        }
        Ok(())
    }

    fn matches_named(&self, parent: RawFd, name: &OsStr) -> Result<bool> {
        #[cfg(target_os = "linux")]
        match with_component(name, |name| {
            Ok(crate::fs_util::namespace::named_directory_binding(
                parent, name,
            )?)
        }) {
            Ok(Some(named)) => {
                return Ok(named.is_directory
                    && named.inode == (self.identity.st_dev, self.identity.st_ino)
                    && named.mount_id == self.mount_id);
            }
            Ok(None) => {} // Incomplete statx support: keep the two old observations.
            Err(RootedFsError::Io(error)) if error.raw_os_error() == Some(libc::ENOENT) => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
        let matches = stat_at_optional(parent, name)?
            .is_some_and(|stat| staging::same_inode(&self.identity, &stat));
        #[cfg(target_os = "linux")]
        let matches = matches
            && with_component(name, |name| {
                Ok(crate::fs_util::namespace::named_mount_id(parent, name)? == Some(self.mount_id))
            })?;
        Ok(matches)
    }

    pub(super) fn raw(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl DirPinCache {
    pub(crate) fn new() -> Self {
        use crate::resource::ProcessProfile;
        let mut limit = MaybeUninit::<libc::rlimit>::uninit();
        // SAFETY: the output is initialized on successful getrlimit only.
        let ample_fds = unsafe {
            libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) == 0
                && limit.assume_init().rlim_cur >= 256
        };
        Self {
            entries: Mutex::new(VecDeque::new()),
            used: Arc::new(AtomicUsize::new(0)),
            limit: if ample_fds && ProcessProfile::current() == ProcessProfile::Normal {
                MAX_DIR_PINS
            } else {
                0
            },
        }
    }

    fn slot(&self) -> Option<PinSlot> {
        loop {
            if self
                .used
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    (used < self.limit).then_some(used + 1)
                })
                .is_ok()
            {
                return Some(PinSlot(Arc::clone(&self.used)));
            }
            // A worker may still own an evicted pin. Fall back if dropping the
            // cache's references cannot make room for this path.
            self.entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pop_front()?;
        }
    }

    pub(crate) fn invalidate(&self) {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub(super) fn get(
        &self,
        rooted: &RootedFs,
        path: &RelativePath,
        source: bool,
    ) -> Result<Option<Arc<DirPin>>> {
        let Some(parent) = path.parent() else {
            return Ok(None);
        };
        if parent.as_path().components().count() > self.limit {
            return Ok(None);
        }
        if !source {
            rooted
                .verify_qualified_namespace_directory(Path::new(""), rooted.root_fd.as_raw_fd())?;
        }
        let mut pin = {
            let entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries
                .iter()
                .rev()
                .filter(|pin| Arc::ptr_eq(&rooted.root_fd, &pin.root) && pin.source == source)
                .filter_map(|entry| {
                    let mut pin = entry;
                    while !parent.as_path().starts_with(pin.path.as_path()) {
                        pin = pin.parent.as_ref()?;
                    }
                    Some(pin)
                })
                .max_by_key(|pin| pin.path.as_path().as_os_str().len())
                .cloned()
        };
        let mut prefix = PathBuf::new();
        if let Some(pin) = &pin {
            prefix.push(pin.path.as_path());
        }
        let rest = parent
            .as_path()
            .strip_prefix(&prefix)
            .map_err(|_| RootedFsError::InvalidRelativePath)?;
        // Verify a cached prefix before using it to open any new components.
        // Exact cache hits are checked once, before returning the parent.
        if let Some(prefix) = &pin {
            if !rest.as_os_str().is_empty() {
                prefix.verify(rooted)?;
            }
        }
        for component in rest.components() {
            let Component::Normal(name) = component else {
                return Err(RootedFsError::InvalidRelativePath);
            };
            let Some(slot) = self.slot() else {
                return Ok(None);
            };
            let fd = open_dir_at(
                pin.as_ref().map_or(rooted.root_fd.as_raw_fd(), |p| p.raw()),
                name,
            )?;
            prefix.push(name);
            let requalify = if !source && rooted.destination_namespace.is_some() {
                rooted.verify_namespace_child(&prefix, fd.as_raw_fd())?;
                !qualify_directory(std::os::fd::AsFd::as_fd(&fd), DirectoryUse::Destination)?
                    .has_static_directory_profile()
            } else {
                false
            };
            let identity = stat_fd(fd.as_raw_fd())?;
            #[cfg(target_os = "linux")]
            let Some(mount_id) =
                crate::fs_util::namespace::mount_id(std::os::fd::AsFd::as_fd(&fd))?
            else {
                return Ok(None);
            };
            pin = Some(Arc::new(DirPin {
                fd: Arc::new(fd),
                parent: pin,
                root: Arc::clone(&rooted.root_fd),
                path: RelativePath::new(prefix.clone())
                    .map_err(|_| RootedFsError::InvalidRelativePath)?,
                identity,
                #[cfg(target_os = "linux")]
                mount_id,
                requalify,
                source,
                _slot: slot,
            }));
        }
        if let Some(pin) = &pin {
            pin.verify(rooted)?;
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries.retain(|entry| !Arc::ptr_eq(entry, pin));
            entries.push_back(Arc::clone(pin));
        }
        Ok(pin)
    }
}

pub(super) enum DirectoryParent {
    Pinned(Arc<DirPin>),
    Walked(Arc<OwnedFd>),
}

impl DirectoryParent {
    pub(super) fn raw(&self) -> RawFd {
        match self {
            Self::Pinned(pin) => pin.raw(),
            Self::Walked(fd) => fd.as_raw_fd(),
        }
    }

    /// Prediction and advance consume the already qualified parent as their
    /// catalogue base. Only use this scoped handle for those catalogue calls.
    pub(super) fn catalogue_at(&self, rooted: &RootedFs, relative: &RelativePath) -> RootedFs {
        let mut scope = rooted.clone();
        if let Some(parent) = relative.parent() {
            scope.namespace_prefix.push(parent.as_path());
        }
        scope.root_fd = Arc::clone(match self {
            Self::Pinned(pin) => &pin.fd,
            Self::Walked(fd) => fd,
        });
        scope
    }

    pub(super) fn verify(&self, rooted: &RootedFs, path: &Path) -> Result<()> {
        match self {
            Self::Pinned(pin) => {
                rooted.verify_qualified_namespace_directory(
                    Path::new(""),
                    rooted.root_fd.as_raw_fd(),
                )?;
                pin.verify(rooted)
            }
            Self::Walked(fd) => rooted.verify_parent_binding_blocking(path, fd),
        }
    }
}

impl RootedFs {
    pub(super) fn with_directory_parent<T>(
        &self,
        path: &RelativePath,
        pins: Option<&DirPinCache>,
        operation: impl FnOnce(DirectoryParent, &OsStr) -> Result<T>,
    ) -> Result<T> {
        let result = (|| {
            if let Some(pins) = pins {
                if let Some(parent) = pins.get(self, path, false)? {
                    let leaf = path
                        .as_path()
                        .file_name()
                        .ok_or(RootedFsError::InvalidRelativePath)?;
                    return operation(DirectoryParent::Pinned(parent), leaf);
                }
            }
            let (parent, leaf) = self.open_parent_blocking(path.as_path())?;
            operation(DirectoryParent::Walked(Arc::new(parent)), &leaf)
        })();
        if let (true, Some(pins)) = (result.is_err(), pins) {
            pins.invalidate();
        }
        result
    }
}

/// Serialize mkdir receipts for the same native parent, including aliases.
/// Stripes bound lock memory independently of the number of directories.
pub(super) fn creation_lock(parent: RawFd) -> Result<std::sync::MutexGuard<'static, ()>> {
    creation_stripe(parent)?
        .lock()
        .map_err(|_| RootedFsError::NamespaceCatalogueTerminal)
}

pub(super) fn creation_stripe(parent: RawFd) -> Result<&'static Mutex<()>> {
    const STRIPES: usize = 128;
    static LOCKS: [Mutex<()>; STRIPES] = [const { Mutex::new(()) }; STRIPES];
    let stat = stat_fd(parent)?;
    // A stripe collision only serializes more work.
    use std::hash::{Hash, Hasher};
    let mut hash = std::hash::DefaultHasher::new();
    (stat.st_dev, stat.st_ino).hash(&mut hash);
    Ok(&LOCKS[hash.finish() as usize % STRIPES])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn cached_parent_rejects_a_named_mount_change_with_the_same_inode() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("parent")).unwrap();
        let rooted = RootedFs::open_blocking(root.path().into()).unwrap();
        let path = RelativePath::new("parent/child").unwrap();
        let pins = DirPinCache {
            limit: 1,
            ..DirPinCache::new()
        };
        let Some(pin) = pins.get(&rooted, &path, false).unwrap() else {
            return; // statx is unavailable, so caching is disabled.
        };
        pins.invalidate();
        let mut pin = Arc::into_inner(pin).unwrap();
        pin.verify(&rooted).unwrap();
        // Model a previously pinned mount while preserving every inode field.
        pin.mount_id ^= 1;
        assert!(matches!(
            pin.verify(&rooted),
            Err(RootedFsError::DestinationChanged(_))
        ));
    }

    #[tokio::test]
    async fn moved_pinned_parent_after_admission_cannot_receive_mkdir() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("parent/nested")).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let path = RelativePath::new("parent/nested/child").unwrap();
        // Force the pin path independently of the test runner's descriptor
        // profile; this fixture has room for just the two ancestry descriptors.
        let pins = Arc::new(DirPinCache {
            limit: 2,
            ..DirPinCache::new()
        });
        assert!(pins.get(&rooted, &path, false).unwrap().is_some());

        let (reached, reached_rx) = tokio::sync::oneshot::channel();
        let (resume, resume_rx) = std::sync::mpsc::channel();
        rooted.pause_mutation_at(
            0,
            PublicationPause {
                point: PublicationPausePoint::AfterAdmission,
                reached,
                resume: resume_rx,
            },
        );
        let worker_pins = Arc::clone(&pins);
        let worker = tokio::task::spawn_blocking(move || {
            rooted.create_directory_pinned_blocking(&path, true, Some(&worker_pins))
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), reached_rx)
            .await
            .unwrap()
            .unwrap();
        let moved = outside.path().join("moved");
        std::fs::rename(root.path().join("parent"), &moved).unwrap();
        std::fs::create_dir_all(root.path().join("parent/nested")).unwrap();
        resume.send(()).unwrap();
        assert!(matches!(
            worker.await.unwrap(),
            Err(RootedFsError::DestinationChanged(_))
        ));
        assert!(!moved.join("nested/child").exists());
        assert!(!root.path().join("parent/nested/child").exists());
        assert!(pins.entries.lock().unwrap().is_empty());
        assert_eq!(pins.used.load(Ordering::Relaxed), 0);
    }
}
