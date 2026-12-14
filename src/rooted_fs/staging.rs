//! Separate private-entry cleanup ownership from its prepared publication seal.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct VerifiedObservation {
    #[cfg(unix)]
    pub(super) stat: libc::stat,
}

#[cfg(unix)]
pub(super) struct OwnedStagingEntry {
    pub(super) file: Arc<File>,
    pub(super) created: libc::stat,
    pub(super) origin: StagingObjectOrigin,
}

/// Only the allocation-owning helper can mint this fact. In particular,
/// registration and a private hardlink do not establish exclusive allocation.
#[cfg(unix)]
pub(super) enum StagingObjectOrigin {
    Allocated,
    Borrowed,
    #[cfg(target_os = "linux")]
    Unnamed,
}

#[cfg(unix)]
impl OwnedStagingEntry {
    pub(super) fn is_unnamed(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            matches!(self.origin, StagingObjectOrigin::Unnamed)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
}

#[cfg(unix)]
pub(super) fn same_inode(before: &libc::stat, after: &libc::stat) -> bool {
    before.st_dev == after.st_dev
        && before.st_ino == after.st_ino
        && before.st_mode & libc::S_IFMT == after.st_mode & libc::S_IFMT
}

/// All properties except atime (our reads), ctime and nlink (native namespace
/// bookkeeping). Callers must check the exact expected nlink delta separately.
#[cfg(unix)]
pub(super) fn same_preserved_state(before: &libc::stat, after: &libc::stat) -> bool {
    let same = same_inode(before, after)
        && before.st_mode == after.st_mode
        && before.st_uid == after.st_uid
        && before.st_gid == after.st_gid
        && before.st_rdev == after.st_rdev
        && before.st_size == after.st_size
        && before.st_mtime == after.st_mtime
        && before.st_mtime_nsec == after.st_mtime_nsec;
    #[cfg(target_os = "macos")]
    let same = same && before.st_flags == after.st_flags;
    same
}

#[cfg(unix)]
pub(super) fn same_observation(before: &libc::stat, after: &libc::stat) -> bool {
    same_preserved_state(before, after)
        && before.st_nlink == after.st_nlink
        && before.st_ctime == after.st_ctime
        && before.st_ctime_nsec == after.st_ctime_nsec
}

impl RootedStagedFile {
    #[cfg(unix)]
    pub(super) fn validate_private_staging_blocking(&self) -> Result<()> {
        self.namespace.verify_group_links_blocking()?;
        self.namespace.verify_private_cleanup_directory_blocking()?;
        self.verify_private_link_topology(&self.observe_original_file()?)
    }

    #[cfg(unix)]
    fn verify_private_link_topology(&self, observed: &VerifiedObservation) -> Result<()> {
        let owned = self
            .namespace
            .staged
            .as_ref()
            .ok_or_else(|| self.namespace.staging_changed())?;
        let links = if owned.is_unnamed() { 0 } else { 1 };
        if self.namespace.group_links.is_none()
            && (owned.created.st_nlink != links
                || observed.stat.st_nlink != links
                || observed.stat.st_mode & libc::S_IFMT != libc::S_IFREG)
        {
            return Err(self.namespace.staging_changed());
        }
        Ok(())
    }
}

// At most a small fixed number of idle directories survive between files.
// A checked-out directory belongs exclusively to one namespace transaction.
#[cfg(unix)]
const MAX_IDLE_DIRECTORIES: usize = 16;

#[cfg(unix)]
#[derive(Default)]
pub(super) struct Pool {
    parent_only: bool,
    state: std::sync::Mutex<PoolState>,
}

#[cfg(unix)]
#[derive(Default)]
struct PoolState {
    idle: Vec<IdleDirectory>,
    shared_root: Option<SharedRootStaging>,
    #[cfg(target_os = "linux")]
    unnamed_supported: Option<bool>,
}

#[cfg(unix)]
struct SharedRootStaging {
    name: OsString,
    directory: Arc<OwnedFd>,
    dev: libc::dev_t,
    mount_id: Option<u64>,
    gid: libc::gid_t,
}

#[cfg(unix)]
pub(super) struct CheckedOutStage {
    pub(super) staging_parent_fd: Arc<OwnedFd>,
    pub(super) staging_dir_name: OsString,
    pub(super) staging_dir_fd: Arc<OwnedFd>,
    pub(super) temp_name: OsString,
    pub(super) reuse_staging_directory: bool,
    pub(super) shared_staging_directory: bool,
    pub(super) parent_is_setgid: bool,
}

#[cfg(unix)]
struct IdleDirectory {
    parent: Arc<OwnedFd>,
    // Any child path of the original parent can verify that parent's binding.
    destination: PathBuf,
    name: OsString,
    directory: Arc<OwnedFd>,
}

#[cfg(unix)]
impl IdleDirectory {
    fn remove(&self, rooted: &RootedFs) -> Result<()> {
        rooted.verify_parent_binding_blocking(&self.destination, &self.parent)?;
        remove_owned_staging_dir_at(
            self.parent.as_raw_fd(),
            self.directory.as_raw_fd(),
            &self.name,
        )
    }

    fn cleanup_error(&self, error: RootedFsError) -> RootedFsError {
        RootedFsError::StagingAbortFailed {
            file: None,
            directory: Some(format!(
                "{}: {error}",
                self.destination.with_file_name(&self.name).display()
            )),
        }
    }
}

#[cfg(unix)]
impl SharedRootStaging {
    fn remove(&self, rooted: &RootedFs) -> Result<()> {
        if rooted.verify_destination_address {
            rooted.verify_root_path_blocking()?;
        }
        remove_owned_staging_dir_at(
            rooted.root_fd.as_raw_fd(),
            self.directory.as_raw_fd(),
            &self.name,
        )
    }

    fn cleanup_error(&self, error: RootedFsError) -> RootedFsError {
        RootedFsError::StagingAbortFailed {
            file: None,
            directory: Some(format!("{}: {error}", Path::new(&self.name).display())),
        }
    }
}

#[cfg(unix)]
impl Pool {
    fn idle_limit(&self) -> usize {
        // A page writer only lends its directory to consecutive siblings.
        if self.parent_only {
            1
        } else {
            MAX_IDLE_DIRECTORIES
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PoolState> {
        // The lock protects only PoolState moves, not filesystem operations.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

// Older kernels may reject O_TMPFILE or reserve AT_EMPTY_PATH for
// privileged callers. Only fall back before any destination link attempt.
#[cfg(target_os = "linux")]
fn unnamed_unavailable(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            libc::EOPNOTSUPP
                | libc::EINVAL
                | libc::EISDIR
                | libc::ENOENT
                | libc::EPERM
                | libc::EACCES
                | libc::ENOSYS
        )
    )
}

#[cfg(unix)]
fn next_shared_file_name() -> OsString {
    let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    OsString::from(format!("f-{id}"))
}

#[cfg(unix)]
impl RootedFs {
    /// One private pool per independent page. Its owner drains it before
    /// returning a receipt, even when publication stops partway through.
    pub(crate) fn for_publication_page(mut self) -> Self {
        self.verify_destination_address = true;
        self.staging_pool = Some(Arc::default());
        self
    }

    /// A single native writer can lend its private directory to the next
    /// sibling. Never replace a session pool or require writes in the root.
    pub(crate) fn sibling_staging(&self) -> Option<Self> {
        if self.staging_pool.is_some() {
            return None;
        }
        let mut root = self.clone();
        root.staging_pool = Some(Arc::new(Pool {
            parent_only: true,
            ..Default::default()
        }));
        Some(root)
    }

    /// A fresh file with no later group links, replacement or metadata setters.
    pub(crate) fn begin_verified_create_blocking(
        &self,
        relative: &RelativePath,
    ) -> Result<RootedStagedFile> {
        // Page parents have already been prepared. A leaf order never
        // authorizes creation of missing ancestors.
        self.verify_root_path_blocking()?;
        let namespace = self.begin_namespace_blocking(
            relative.as_path(),
            ExpectedDestination::Absent,
            StagingOrigin::Created,
        )?;
        #[cfg(target_os = "linux")]
        {
            let mut namespace = namespace;
            match namespace.try_unnamed_create() {
                Ok(Some(file)) => Ok(RootedStagedFile { file, namespace }),
                Ok(None) => Self::create_regular_stage(namespace),
                Err(error) => Err(namespace.abort_after(error)),
            }
        }
        #[cfg(not(target_os = "linux"))]
        Self::create_regular_stage(namespace)
    }

    pub(super) fn checkout_staging_directory(
        &self,
        relative: &Path,
        parent: &Arc<OwnedFd>,
        expected: ExpectedDestination,
        origin: StagingOrigin,
        mount: crate::fs_util::namespace::MountCapabilities,
    ) -> Result<CheckedOutStage> {
        let parent_stat = stat_fd(parent.as_raw_fd())?;
        let parent_is_setgid = parent_stat.st_mode & libc::S_ISGID != 0;

        let pool = self.staging_pool.as_ref().filter(|_| {
            mount.enforces_private_permissions && matches!(origin, StagingOrigin::Created)
        });
        if let Some(shared_pool) = pool {
            if !shared_pool.parent_only && self.verify_destination_address && !parent_is_setgid {
                let root_stat = if Arc::ptr_eq(parent, &self.root_fd) {
                    parent_stat
                } else {
                    stat_fd(self.root_fd.as_raw_fd())?
                };
                if parent_stat.st_dev == root_stat.st_dev
                    && parent_stat.st_gid == root_stat.st_gid
                    && (root_stat.st_mode & libc::S_ISGID) == 0
                {
                    let root_mount = if Arc::ptr_eq(parent, &self.root_fd) {
                        mount
                    } else {
                        Self::destination_mount(self.root_fd.as_ref())?
                    };
                    // With no mount ID on Linux, only the same held root is a
                    // qualified sharing candidate (bind mounts can share st_dev).
                    let same_mount = mount.mount_id == root_mount.mount_id
                        && (!cfg!(target_os = "linux")
                            || mount.mount_id.is_some()
                            || Arc::ptr_eq(parent, &self.root_fd));
                    if same_mount {
                        let existing = shared_pool.lock().shared_root.as_ref().map(|shared| {
                            (
                                shared.name.clone(),
                                Arc::clone(&shared.directory),
                                shared.dev,
                                shared.mount_id,
                                shared.gid,
                            )
                        });
                        if let Some((name, directory, dev, mount_id, gid)) = existing {
                            if dev == parent_stat.st_dev
                                && mount_id == mount.mount_id
                                && gid == parent_stat.st_gid
                            {
                                let held = stat_fd(directory.as_raw_fd())?;
                                let named = stat_at_optional(self.root_fd.as_raw_fd(), &name)?;
                                if named.is_some_and(|named| same_inode(&held, &named)) {
                                    return Ok(CheckedOutStage {
                                        staging_parent_fd: Arc::clone(&self.root_fd),
                                        staging_dir_name: name,
                                        staging_dir_fd: directory,
                                        temp_name: next_shared_file_name(),
                                        reuse_staging_directory: false,
                                        shared_staging_directory: true,
                                        parent_is_setgid: false,
                                    });
                                }
                                return Err(RootedFsError::StagingDirectoryChanged);
                            }
                        } else {
                            let mut created = None;
                            for _ in 0..TEMP_CREATE_ATTEMPTS {
                                let name = next_temp_name();
                                match create_private_staging_dir_at(
                                    self,
                                    self.root_fd.as_raw_fd(),
                                    &name,
                                    root_mount,
                                ) {
                                    Ok(directory) => {
                                        created = Some((name, Arc::new(directory)));
                                        break;
                                    }
                                    Err(RootedFsError::Io(error))
                                        if error.raw_os_error() == Some(libc::EEXIST) => {}
                                    Err(error) => return Err(error),
                                }
                            }
                            let (created_name, created_dir) = created
                                .ok_or(RootedFsError::StagingNameExhausted(TEMP_CREATE_ATTEMPTS))?;
                            let created_stat = stat_fd(created_dir.as_raw_fd())?;
                            let installed = {
                                let mut state = shared_pool.lock();
                                if let Some(existing) = &state.shared_root {
                                    Err((existing.name.clone(), Arc::clone(&existing.directory)))
                                } else {
                                    state.shared_root = Some(SharedRootStaging {
                                        name: created_name.clone(),
                                        directory: Arc::clone(&created_dir),
                                        dev: created_stat.st_dev,
                                        mount_id: mount.mount_id,
                                        gid: created_stat.st_gid,
                                    });
                                    Ok((created_name.clone(), Arc::clone(&created_dir)))
                                }
                            };
                            match installed {
                                Ok((name, directory)) => {
                                    return Ok(CheckedOutStage {
                                        staging_parent_fd: Arc::clone(&self.root_fd),
                                        staging_dir_name: name,
                                        staging_dir_fd: directory,
                                        temp_name: next_shared_file_name(),
                                        reuse_staging_directory: false,
                                        shared_staging_directory: true,
                                        parent_is_setgid: false,
                                    });
                                }
                                Err((name, directory)) => {
                                    remove_owned_staging_dir_at(
                                        self.root_fd.as_raw_fd(),
                                        created_dir.as_raw_fd(),
                                        &created_name,
                                    )?;
                                    let held = stat_fd(directory.as_raw_fd())?;
                                    let named = stat_at_optional(self.root_fd.as_raw_fd(), &name)?;
                                    if named.is_some_and(|named| same_inode(&held, &named)) {
                                        return Ok(CheckedOutStage {
                                            staging_parent_fd: Arc::clone(&self.root_fd),
                                            staging_dir_name: name,
                                            staging_dir_fd: directory,
                                            temp_name: next_shared_file_name(),
                                            reuse_staging_directory: false,
                                            shared_staging_directory: true,
                                            parent_is_setgid: false,
                                        });
                                    }
                                    return Err(RootedFsError::StagingDirectoryChanged);
                                }
                            }
                        }
                    }
                }
            }
        }

        // Only the page-owned pool lends a directory between updates. Keep
        // deferred-unlink and provisional filesystems on single-use stages.
        let pool = pool.filter(|pool| {
            if pool.parent_only {
                mount.class == crate::fs_util::namespace::MountClass::Native
                    && matches!(
                        expected,
                        ExpectedDestination::Absent | ExpectedDestination::Unchanged(_)
                    )
            } else {
                matches!(expected, ExpectedDestination::Absent)
            }
        });
        if let Some(pool) = pool {
            let (idle, evicted) = {
                let mut state = pool.lock();
                let idle = &mut state.idle;
                match idle
                    .iter()
                    .rposition(|entry| entry.destination.parent() == relative.parent())
                {
                    Some(slot) => (Some(idle.remove(slot)), None),
                    // A copy can traverse far more directories than fit in the
                    // pool. Let the new working set displace old idle stages.
                    None if idle.len() == pool.idle_limit() => (None, Some(idle.remove(0))),
                    None => (None, None),
                }
            };
            if let Some(evicted) = evicted {
                evicted
                    .remove(self)
                    .map_err(|error| evicted.cleanup_error(error))?;
            }
            if let Some(idle) = idle {
                let valid: Result<bool> = (|| {
                    let original = if Arc::ptr_eq(parent, &idle.parent) {
                        parent_stat
                    } else {
                        stat_fd(idle.parent.as_raw_fd())?
                    };
                    let directory = stat_fd(idle.directory.as_raw_fd())?;
                    let named = stat_at_optional(parent.as_raw_fd(), &idle.name)?;
                    Ok(same_inode(&parent_stat, &original)
                        && named.is_some_and(|named| same_inode(&named, &directory)))
                })();
                match valid {
                    Ok(true) => {
                        return Ok(CheckedOutStage {
                            staging_parent_fd: Arc::clone(parent),
                            staging_dir_name: idle.name,
                            staging_dir_fd: idle.directory,
                            temp_name: OsString::from("contents"),
                            reuse_staging_directory: true,
                            shared_staging_directory: false,
                            parent_is_setgid,
                        });
                    }
                    result => {
                        let operation = result
                            .err()
                            .unwrap_or(RootedFsError::StagingDirectoryChanged);
                        return Err(match idle.remove(self) {
                            Ok(()) => operation,
                            Err(error) => RootedFsError::StagingOperationAbortFailed {
                                operation: operation.to_string(),
                                abort: idle.cleanup_error(error).to_string(),
                            },
                        });
                    }
                }
            }
        }
        for _ in 0..TEMP_CREATE_ATTEMPTS {
            let name = next_temp_name();
            match create_private_staging_dir_at(self, parent.as_raw_fd(), &name, mount) {
                Ok(directory) => {
                    return Ok(CheckedOutStage {
                        staging_parent_fd: Arc::clone(parent),
                        staging_dir_name: name,
                        staging_dir_fd: Arc::new(directory),
                        temp_name: OsString::from("contents"),
                        reuse_staging_directory: pool.is_some(),
                        shared_staging_directory: false,
                        parent_is_setgid,
                    });
                }
                Err(RootedFsError::Io(error)) if error.raw_os_error() == Some(libc::EEXIST) => {}
                Err(error) => return Err(error),
            }
        }
        Err(RootedFsError::StagingNameExhausted(TEMP_CREATE_ATTEMPTS))
    }

    pub(crate) fn drain_staging_blocking(&self) -> Result<()> {
        let Some(pool) = self.staging_pool.clone() else {
            return Ok(());
        };
        let (idle, shared_root) = {
            let mut state = pool.lock();
            (std::mem::take(&mut state.idle), state.shared_root.take())
        };
        let mut failure = None;
        for entry in idle {
            if let Err(error) = entry.remove(self) {
                failure.get_or_insert_with(|| entry.cleanup_error(error));
            }
        }
        if let Some(shared) = shared_root {
            if let Err(error) = shared.remove(self) {
                failure.get_or_insert_with(|| shared.cleanup_error(error));
            }
        }
        failure.map_or(Ok(()), Err)
    }

    pub(crate) async fn drain_staging(&self) -> Result<()> {
        let rooted = self.clone();
        tokio::task::spawn_blocking(move || rooted.drain_staging_blocking())
            .await
            .map_err(|error| RootedFsError::Worker(error.to_string()))?
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn sibling_updates_reuse_only_the_parent_stage_and_recheck_each_identity() {
    use std::io::Write;
    let fixture = tempfile::tempdir().unwrap();
    let dir = fixture.path().join("children");
    std::fs::create_dir(&dir).unwrap();
    for name in ["a", "b"] {
        std::fs::write(dir.join(name), b"old").unwrap();
    }
    let mut root = RootedFs::open(fixture.path().to_owned()).await.unwrap();
    if RootedFs::destination_mount(root.root_fd.as_ref())
        .unwrap()
        .class
        != crate::fs_util::namespace::MountClass::Native
    {
        return;
    }
    root.verify_destination_address = true;
    let root = root.sibling_staging().unwrap();
    assert!(root.sibling_staging().is_none());
    let a = RelativePath::new("children/a").unwrap();
    let b = RelativePath::new("children/b").unwrap();
    let expected = |path| {
        ExpectedDestination::Unchanged(root.path_identity_blocking(path).unwrap().unwrap().1)
    };
    let old_a = expected(&a);
    let mut first = root.begin_local_staged_file_blocking(&a, old_a).unwrap();
    let stage = dir.join(&first.namespace.staging_dir_name);
    assert!(stage.is_dir());
    first.file_mut().write_all(b"new").unwrap();
    first.commit().unwrap();
    let second = root
        .begin_local_staged_file_blocking(&b, expected(&b))
        .unwrap();
    assert_eq!(stage, dir.join(&second.namespace.staging_dir_name));
    second.abort().unwrap();
    assert!(matches!(
        root.begin_local_staged_file_blocking(&a, old_a),
        Err(RootedFsError::DestinationChanged(_))
    ));
    let other = RelativePath::new("other").unwrap();
    let next = root
        .begin_local_staged_file_blocking(&other, ExpectedDestination::Absent)
        .unwrap();
    assert!(
        !stage.exists(),
        "changing parents must retire the previous stage"
    );
    next.abort().unwrap();
    root.drain_staging().await.unwrap();
    assert_eq!(std::fs::read(dir.join("a")).unwrap(), b"new");
    assert_eq!(std::fs::read(dir.join("b")).unwrap(), b"old");
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn a_full_pool_rotates_parents_and_does_not_remove_foreign_staging_names() {
    let fixture = tempfile::tempdir().unwrap();
    let mut root = RootedFs::open(fixture.path().to_path_buf()).await.unwrap();
    // Exercise the session pool's parent-local fallback, not the one-slot page pool.
    root.staging_pool = Some(Arc::default());
    let stage = |i| {
        let relative = RelativePath::new(format!("d{i}/new")).unwrap();
        root.begin_staged_file_with_expectation_blocking(&relative, ExpectedDestination::Absent)
    };
    for i in 0..=MAX_IDLE_DIRECTORIES {
        std::fs::create_dir(fixture.path().join(format!("d{i}"))).unwrap();
        stage(i).unwrap().abort().unwrap();
    }
    assert_eq!(
        std::fs::read_dir(fixture.path().join("d0"))
            .unwrap()
            .count(),
        0
    );
    let active = stage(MAX_IDLE_DIRECTORIES).unwrap();
    let named = fixture
        .path()
        .join(format!("d{MAX_IDLE_DIRECTORIES}"))
        .join(&active.namespace.staging_dir_name);
    active.abort().unwrap();
    let moved = fixture.path().join("moved");
    std::fs::rename(&named, &moved).unwrap();
    std::fs::create_dir(&named).unwrap();
    std::fs::write(named.join("foreign"), b"keep").unwrap();
    assert!(matches!(
        stage(MAX_IDLE_DIRECTORIES),
        Err(RootedFsError::StagingOperationAbortFailed { .. })
    ));
    root.drain_staging().await.unwrap();
    assert!(moved.is_dir());
    assert_eq!(std::fs::read(named.join("foreign")).unwrap(), b"keep");
    for i in 0..MAX_IDLE_DIRECTORIES {
        assert_eq!(
            std::fs::read_dir(fixture.path().join(format!("d{i}")))
                .unwrap()
                .count(),
            0
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn verified_create_qualifies_first_link_and_preserves_seal_and_absence() {
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    let fixture = tempfile::tempdir().unwrap();
    let mut root = RootedFs::open(fixture.path().to_path_buf()).await.unwrap();
    root.verify_destination_address = true;
    let pool = Arc::new(Pool::default());
    root.staging_pool = Some(Arc::clone(&pool));
    let begin = |name: &str| {
        let path = RelativePath::new(name).unwrap();
        root.begin_verified_create_blocking(&path).unwrap()
    };
    let first = begin("first");
    assert_eq!(first.file.metadata().unwrap().nlink(), 1);
    first.abort().unwrap();
    let supported = pool.lock().unnamed_supported == Some(true);
    let admission = PublicationAdmission::default();
    for name in ["new", "arrival", "tamper", "cancel", "abort", "fallback"] {
        if name == "fallback" {
            pool.lock().unnamed_supported = Some(false);
        }
        let mut stage = begin(name);
        let output = fixture.path().join(name);
        let unnamed = supported && name != "fallback";
        assert_eq!(stage.file.metadata().unwrap().nlink(), u64::from(!unnamed));
        stage.file_mut().write_all(b"verified").unwrap();
        assert_eq!(
            stage.staged_hash_blocking().unwrap(),
            blake3::hash(b"verified")
        );
        assert!(!output.exists());
        match name {
            "arrival" => {
                std::fs::write(&output, b"foreign").unwrap();
                assert!(matches!(
                    stage.commit_finalized_blocking(&admission),
                    Err(RootedFsError::DestinationChanged(_))
                ));
                assert_eq!(std::fs::read(&output).unwrap(), b"foreign");
            }
            "tamper" => {
                stage.file_mut().write_all(b"extra").unwrap();
                assert!(matches!(
                    stage.commit_finalized_blocking(&admission),
                    Err(RootedFsError::StagingEntryChanged(_))
                ));
                assert!(!output.exists());
            }
            "cancel" => {
                let closed = PublicationAdmission::default();
                closed.close();
                assert!(matches!(
                    stage.commit_finalized_blocking(&closed),
                    Err(RootedFsError::CommitCancelled)
                ));
                assert!(!output.exists());
            }
            "abort" => stage.abort().unwrap(),
            _ => {
                stage.commit_finalized_blocking(&admission).unwrap();
                assert_eq!(std::fs::read(&output).unwrap(), b"verified");
                assert_eq!(std::fs::metadata(output).unwrap().nlink(), 1);
            }
        }
    }
    root.drain_staging().await.unwrap();
    assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), 3);
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn shared_root_staging_shares_one_dir_across_parents_and_refuses_tampering() {
    use std::io::Write;
    let fixture = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(fixture.path().join("a/sub")).unwrap();
    std::fs::create_dir_all(fixture.path().join("b/sub")).unwrap();
    std::fs::write(fixture.path().join("b/sub/existing"), b"old").unwrap();
    let mut root = RootedFs::open(fixture.path().to_path_buf()).await.unwrap();
    root.verify_destination_address = true;
    root.staging_pool = Some(Arc::default());
    let existing_id = root
        .path_identity_blocking(&RelativePath::new("b/sub/existing").unwrap())
        .unwrap()
        .unwrap()
        .1;

    let mut s1 = root
        .begin_staged_file_with_expectation_blocking(
            &RelativePath::new("a/sub/new").unwrap(),
            ExpectedDestination::Absent,
        )
        .unwrap();
    let mut s2 = root
        .begin_staged_file_with_expectation_blocking(
            &RelativePath::new("b/sub/existing").unwrap(),
            ExpectedDestination::Unchanged(existing_id),
        )
        .unwrap();
    assert_eq!(s1.namespace.staging_dir_name, s2.namespace.staging_dir_name);
    assert_ne!(s1.namespace.temp_name, s2.namespace.temp_name);
    let shared_path = fixture.path().join(&s1.namespace.staging_dir_name);
    assert!(shared_path.is_dir());
    assert_eq!(
        std::fs::read_dir(fixture.path().join("a/sub"))
            .unwrap()
            .count(),
        0
    );
    s1.file_mut().write_all(b"created").unwrap();
    s2.file_mut().write_all(b"updated").unwrap();
    s1.commit().unwrap();
    s2.commit().unwrap();
    assert_eq!(
        std::fs::read(fixture.path().join("a/sub/new")).unwrap(),
        b"created"
    );
    assert_eq!(
        std::fs::read(fixture.path().join("b/sub/existing")).unwrap(),
        b"updated"
    );

    // Replacing the shared root staging directory must fail without deleting the foreign directory.
    let moved = fixture.path().join("moved-stage");
    std::fs::rename(&shared_path, &moved).unwrap();
    std::fs::create_dir(&shared_path).unwrap();
    std::fs::write(shared_path.join("foreign"), b"keep").unwrap();
    assert!(matches!(
        root.begin_staged_file_with_expectation_blocking(
            &RelativePath::new("a/sub/another").unwrap(),
            ExpectedDestination::Absent,
        ),
        Err(RootedFsError::StagingDirectoryChanged)
    ));
    assert!(root.drain_staging().await.is_err());
    assert!(moved.is_dir());
    assert_eq!(std::fs::read(shared_path.join("foreign")).unwrap(), b"keep");
}

#[cfg(unix)]
impl RootedNamespaceTransaction {
    pub(super) fn release_private_directory_blocking(&mut self) -> Result<()> {
        if self.shared_staging_directory {
            return self.verify_private_cleanup_directory_blocking();
        }
        if self.reuse_staging_directory {
            self.verify_private_cleanup_directory_blocking()?;
            let pool = self
                .rooted
                .staging_pool
                .as_ref()
                .expect("reusable stage requires a pool");
            let mut state = pool.lock();
            let idle = &mut state.idle;
            if idle.len() < pool.idle_limit() {
                idle.push(IdleDirectory {
                    parent: Arc::clone(&self.parent_fd),
                    destination: self.destination_path.clone(),
                    name: self.staging_dir_name.clone(),
                    directory: Arc::clone(&self.staging_dir_fd),
                });
                return Ok(());
            }
        }
        self.remove_private_directory_blocking()
    }

    /// A FUSE server may process the last release after a successful unlink
    /// has hidden the private link. Let it finish, but never unlink a hidden
    /// name ourselves. The caller still proves the exact -1 link transition.
    #[cfg(target_os = "linux")]
    pub(super) fn settle_fuse_stage_directory(
        &mut self,
        result: Result<()>,
        link_advanced: &mut bool,
    ) -> Result<()> {
        use crate::fs_util::namespace::MountClass;
        fn not_empty(result: &Result<()>) -> bool {
            matches!(result, Err(RootedFsError::Io(error)) if error.raw_os_error() == Some(libc::ENOTEMPTY))
        }
        if !not_empty(&result)
            || !matches!(self.mount.class, MountClass::Fuse | MountClass::Ntfs3g)
            || self.reuse_staging_directory
            || self.shared_staging_directory
            || self.group_links.is_some()
            || self.strict_cleanup
            || !self.staged.as_ref().is_some_and(|owned| {
                matches!(owned.origin, StagingObjectOrigin::Allocated)
                    && owned.created.st_mode & libc::S_IFMT == libc::S_IFREG
            })
        {
            return result;
        }
        let before = self.sealed.ok_or_else(|| self.staging_changed())?;
        let mut removal = result;
        for delay_ms in [1, 2, 4, 8, 16, 32, 64] {
            self.verify_private_directory_name_blocking()?;
            if !self.only_deferred_fuse_link_remains(&before.stat)? {
                break;
            }
            // Save the first complete transition. Waiting for directory cleanup
            // must not allow a later change to refresh that seal.
            if !*link_advanced {
                *link_advanced = self.try_advance_staging(-1, true)?;
            }
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            self.verify_parent_binding()?;
            removal = self.remove_private_directory_blocking();
            if !not_empty(&removal) {
                break;
            }
        }
        removal
    }

    #[cfg(target_os = "linux")]
    pub(super) fn only_deferred_fuse_link_remains(&self, before: &libc::stat) -> Result<bool> {
        let fd = self.staging_dir_fd.as_raw_fd();
        let mut pending_link = false;
        for entry in crate::fs_util::directory_stream::DirectoryStream::open(fd)? {
            let name = entry?;
            if !self.mount.defers_name(name.as_bytes()) || pending_link {
                return Ok(false);
            }
            if let Some(named) = stat_at_optional(fd, &name)? {
                if !same_preserved_state(before, &named) {
                    return Ok(false);
                }
                pending_link = true;
            }
        }
        // It may already be empty: release can win between rmdir and readdir.
        Ok(true)
    }

    #[cfg(unix)]
    pub(super) fn staging_changed(&self) -> RootedFsError {
        RootedFsError::StagingEntryChanged(self.destination_path.clone())
    }

    /// Register immediately after creation, before fallible metadata preparation.
    /// An absent owner is never a wildcard permitting cleanup of a named entry.
    #[cfg(unix)]
    pub(super) fn register_staging(&mut self, file: &File) -> Result<()> {
        self.register_observed_staging(file, stat_fd(file.as_raw_fd())?)
    }

    /// Preserve a checked creation observation rather than adopting later
    /// link-count changes while retaining the genuine descriptor pin.
    #[cfg(unix)]
    pub(super) fn register_observed_staging(
        &mut self,
        file: &File,
        created: libc::stat,
    ) -> Result<()> {
        // Cached inode numbers authorize cleanup only while a descriptor pins
        // that inode against reuse, including descriptor-exhaustion failures.
        self.take_staging_pin(file.try_clone()?, created, StagingObjectOrigin::Borrowed);
        self.observe_staging()?;
        Ok(())
    }

    #[cfg(unix)]
    pub(super) fn take_staging_pin(
        &mut self,
        file: File,
        created: libc::stat,
        origin: StagingObjectOrigin,
    ) {
        self.staged = Some(OwnedStagingEntry {
            file: Arc::new(file),
            created,
            origin,
        });
        self.cleanup_owned = Some(created);
    }

    /// Qualify both operations with a real private file on this pool's mount.
    /// Concurrent first writers may each install their own private name.
    /// A failed destination link never falls back to a second publication.
    #[cfg(target_os = "linux")]
    fn try_unnamed_create(&mut self) -> Result<Option<File>> {
        if !self.shared_staging_directory
            || self.mount.class != crate::fs_util::namespace::MountClass::Native
        {
            return Ok(None);
        }
        let Some(pool) = &self.rooted.staging_pool else {
            return Ok(None);
        };
        let supported = pool.lock().unnamed_supported;
        if supported == Some(false) {
            return Ok(None);
        }
        let file = match open_unnamed_stage(&self.staging_dir_fd) {
            Ok(file) => file,
            Err(error) if unnamed_unavailable(&error) => {
                pool.lock().unnamed_supported = Some(false);
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        if supported.is_none() {
            match link_unnamed_stage(&file, &self.staging_dir_fd, &self.temp_name) {
                Ok(()) => {
                    pool.lock().unnamed_supported = Some(true);
                    return self.pin_named_stage(file).map(Some);
                }
                Err(RootedFsError::Io(error)) if unnamed_unavailable(&error) => {
                    pool.lock().unnamed_supported = Some(false);
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        }
        let created = stat_fd(file.as_raw_fd())?;
        if created.st_nlink != 0 || created.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(self.staging_changed());
        }
        self.staged = Some(OwnedStagingEntry {
            file: Arc::new(file.try_clone()?),
            created,
            origin: StagingObjectOrigin::Unnamed,
        });
        Ok(Some(file))
    }

    /// Retain the exclusive creator FD before fallible writer-FD duplication.
    #[cfg(unix)]
    pub(super) fn create_regular_staging_file_blocking(&mut self) -> Result<File> {
        let file = create_staging_file_at(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?;
        self.pin_named_stage(file)
    }

    #[cfg(unix)]
    fn pin_named_stage(&mut self, file: File) -> Result<File> {
        #[cfg(test)]
        self.rooted
            .pause_mutation(PublicationPausePoint::AfterPrivateFileCreation);
        let created = stat_fd(file.as_raw_fd())?;
        self.take_staging_pin(file, created, StagingObjectOrigin::Allocated);
        let named = stat_at_optional(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?;
        let owned = self.staged.as_ref().ok_or_else(|| self.staging_changed())?;
        let matches_created = if self.allows_provisional_stage(owned) {
            self.verify_private_cleanup_directory_blocking()?;
            named.is_some_and(|named| Self::provisional_binding(&created, &named))
        } else {
            named.is_some_and(|named| same_observation(&created, &named))
        };
        if created.st_nlink != 1 || !matches_created {
            return Err(self.staging_changed());
        }
        Ok(self
            .staged
            .as_ref()
            .ok_or_else(|| self.staging_changed())?
            .file
            .try_clone()?)
    }

    #[cfg(unix)]
    pub(super) fn allows_provisional_stage(&self, owned: &OwnedStagingEntry) -> bool {
        self.rooted.mount_policy.assume_exclusive
            && self.mount.provisional_inode_on_write
            && self.group_links.is_none()
            && !self.strict_cleanup
            && matches!(owned.origin, StagingObjectOrigin::Allocated)
            && owned.created.st_mode & libc::S_IFMT == libc::S_IFREG
    }

    #[cfg(unix)]
    pub(super) fn provisional_binding(before: &libc::stat, after: &libc::stat) -> bool {
        before.st_dev == after.st_dev
            && after.st_mode & libc::S_IFMT == libc::S_IFREG
            && before.st_size == after.st_size
            && after.st_nlink == 1
    }

    #[cfg(unix)]
    pub(super) fn observe_staging(&self) -> Result<VerifiedObservation> {
        let owned = self.staged.as_ref().ok_or_else(|| self.staging_changed())?;
        let held = stat_fd(owned.file.as_raw_fd())?;
        if owned.is_unnamed() {
            if !same_inode(&owned.created, &held) || held.st_nlink != 0 {
                return Err(self.staging_changed());
            }
        } else {
            let named = stat_at_optional(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?
                .ok_or_else(|| self.staging_changed())?;
            if self.allows_provisional_stage(owned) {
                self.verify_private_cleanup_directory_blocking()?;
                if held.st_dev != owned.created.st_dev
                    || !Self::provisional_binding(&held, &held)
                    || !Self::provisional_binding(&held, &named)
                {
                    return Err(self.staging_changed());
                }
            } else if !same_inode(&owned.created, &held) || !same_observation(&held, &named) {
                return Err(self.staging_changed());
            }
        }
        if let Some(sealed) = self.sealed {
            if !same_observation(&sealed.stat, &held) {
                return Err(self.staging_changed());
            }
        }
        Ok(VerifiedObservation { stat: held })
    }

    #[cfg(unix)]
    pub(super) fn seal_staging(&mut self) -> Result<()> {
        let observed = self.observe_staging()?;
        self.sealed.get_or_insert(observed);
        Ok(())
    }

    /// Advance only our exact namespace link-count transition. Stat checks do
    /// not isolate a foreign ctime-only edit during our syscall; this is not CAS.
    #[cfg(unix)]
    pub(super) fn advance_staging(&mut self, link_delta: i8) -> Result<()> {
        self.try_advance_staging(link_delta, false).map(|_| ())
    }

    #[cfg(unix)]
    fn try_advance_staging(&mut self, link_delta: i8, allow_pending: bool) -> Result<bool> {
        let before = self.sealed.ok_or_else(|| self.staging_changed())?.stat;
        let owned = self.staged.as_ref().ok_or_else(|| self.staging_changed())?;
        let after = stat_fd(owned.file.as_raw_fd())?;
        let links = match link_delta {
            1 => before.st_nlink.checked_add(1),
            -1 => before.st_nlink.checked_sub(1),
            0 => Some(before.st_nlink),
            _ => None,
        };
        if !same_preserved_state(&before, &after) {
            return Err(self.staging_changed());
        }
        if links == Some(after.st_nlink) {
            self.sealed = Some(VerifiedObservation { stat: after });
            Ok(true)
        } else if allow_pending && after.st_nlink == before.st_nlink {
            Ok(false)
        } else {
            Err(self.staging_changed())
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn pin_linked_publication(&mut self, data: Option<&mut File>) -> Result<()> {
        if !matches!(
            self.expected_destination,
            HeldDestinationExpectation::Absent
        ) || self.cleanup_owned.is_none()
            || (data.is_none()
                && !self
                    .staged
                    .as_ref()
                    .is_some_and(|owned| matches!(owned.origin, StagingObjectOrigin::Allocated)))
        {
            return Ok(());
        }
        let parent = Arc::clone(&self.parent_fd);
        let leaf = self.destination_name.clone();
        self.handoff_observation_pin(data, &parent, &leaf)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn close_private_data_before_abort(
        &mut self,
        data: Option<&mut File>,
    ) -> Result<()> {
        let parent = Arc::clone(&self.staging_dir_fd);
        let leaf = self.temp_name.clone();
        self.verify_private_cleanup_directory_blocking()?;
        if stat_at_optional(parent.as_raw_fd(), &leaf)?.is_some() {
            self.handoff_observation_pin(data, &parent, &leaf)?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn handoff_provisional_stage(&mut self, data: &mut File) -> Result<()> {
        let before = self.observe_staging()?.stat;
        if !same_observation(&before, &stat_fd(data.as_raw_fd())?) {
            return Err(self.staging_changed());
        }
        let pin = with_component(&self.temp_name, |name| {
            // SAFETY: the stage directory is held and name is a live C string.
            let fd = unsafe {
                libc::openat(
                    self.staging_dir_fd.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_EVTONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            // SAFETY: openat returned a new descriptor.
            Ok(unsafe { File::from_raw_fd(fd) })
        })?;
        let pinned = stat_fd(pin.as_raw_fd())?;
        if !Self::provisional_binding(&before, &pinned) {
            return Err(self.staging_changed());
        }
        let data_pin = pin.try_clone()?;
        *data = data_pin;
        let staging_changed = self.staging_changed();
        self.staged.as_mut().ok_or(staging_changed)?.file = Arc::new(pin);
        self.verify_private_cleanup_directory_blocking()?;
        let named = stat_at_no_follow(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?;
        if !Self::provisional_binding(&before, &named) {
            return Err(self.staging_changed());
        }
        // Closing the data description can itself finish allocation. Keep
        // the original size/device seal for the verified namespace move.
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn reopen_provisional_publication(&mut self, data: &mut File) -> Result<()> {
        let before = self.sealed.ok_or_else(|| self.staging_changed())?.stat;
        let parent = self.parent_fd.as_raw_fd();
        let named = stat_at_no_follow(parent, &self.destination_name)?;
        let opened = open_file_at(parent, &self.destination_name)?;
        let held = stat_fd(opened.as_raw_fd())?;
        if !Self::provisional_binding(&before, &named) || !same_observation(&held, &named) {
            return Err(self.staging_changed());
        }
        *data = opened;
        self.sealed = Some(VerifiedObservation { stat: held });
        Ok(())
    }

    /// These mounts can defer unlink of an open pathname until the data descriptors
    /// close. O_PATH does not open the file on the server. Keep the original
    /// seal on a surviving public link, or on the private name for terminal
    /// abort where no subsequent work can depend on the retired observation.
    #[cfg(target_os = "linux")]
    pub(super) fn handoff_observation_pin(
        &mut self,
        data: Option<&mut File>,
        parent: &OwnedFd,
        leaf: &OsStr,
    ) -> Result<()> {
        let before = self.observe_staging()?.stat;
        let name = component_cstring(leaf)?;
        // SAFETY: the parent is held, and name is a live single component.
        // O_PATH|O_NOFOLLOW acquires only the binding, not an I/O handle.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: successful openat returned a new owned descriptor.
        let pin = unsafe { File::from_raw_fd(fd) };
        let pinned = stat_fd(pin.as_raw_fd())?;
        if !same_observation(&before, &pinned) {
            return Err(self.staging_changed());
        }
        let Some(owned) = self.staged.as_mut() else {
            return Err(self.staging_changed());
        };
        owned.file = Arc::new(if let Some(data) = data {
            if !same_observation(&before, &stat_fd(data.as_raw_fd())?) {
                return Err(RootedFsError::StagingEntryChanged(
                    self.destination_path.clone(),
                ));
            }
            let next = pin.try_clone()?;
            *data = pin;
            next
        } else {
            pin
        });
        Ok(())
    }

    #[cfg(unix)]
    pub(super) fn verify_private_cleanup_parent_blocking(&self) -> Result<()> {
        if self.shared_staging_directory {
            if let Some(parent) = &self.batch_parent {
                return parent.verify_root_path(&self.rooted);
            }
            return self.rooted.verify_root_path_blocking();
        }
        if !self.rooted.verify_destination_address && !self.strict_cleanup {
            return Ok(());
        }
        self.rooted
            .verify_parent_binding_blocking(&self.destination_path, &self.parent_fd)
    }

    /// A held creator directory alone is insufficient: it may have been moved
    /// into SOURCE. Check its original DST parent/name before touching children.
    #[cfg(unix)]
    pub(super) fn verify_private_cleanup_directory_blocking(&self) -> Result<()> {
        self.verify_private_cleanup_parent_blocking()?;
        self.verify_private_directory_name_blocking()
    }

    /// Check the private name after the caller has just verified the parent.
    #[cfg(unix)]
    pub(super) fn verify_private_directory_name_blocking(&self) -> Result<()> {
        let held = stat_fd(self.staging_dir_fd.as_raw_fd())?;
        let named = stat_at_optional(self.staging_parent_fd.as_raw_fd(), &self.staging_dir_name)?;
        if named.as_ref().is_some_and(|named| same_inode(&held, named))
            || (named.is_none() && held.st_nlink == 0)
        {
            Ok(())
        } else {
            Err(RootedFsError::StagingDirectoryChanged)
        }
    }

    #[cfg(unix)]
    pub(super) fn remove_owned_contents(&mut self) -> Result<bool> {
        if self
            .staged
            .as_ref()
            .is_some_and(OwnedStagingEntry::is_unnamed)
        {
            // No private name was ever acquired. Closing the FDs suffices.
            return Ok(false);
        }
        if self.disposition == NamespaceDisposition::Published && self.cleanup_owned.is_none() {
            // A replacement rename consumed our private file. Do not walk
            // the parent to acquire unlink authority we cannot use; release
            // of the private directory still validates its binding.
            return if stat_at_optional(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?.is_none()
            {
                Ok(false)
            } else {
                Err(self.staging_changed())
            };
        }
        self.verify_private_cleanup_directory_blocking()?;
        let Some(named) = stat_at_optional(self.staging_dir_fd.as_raw_fd(), &self.temp_name)?
        else {
            return Ok(false);
        };
        let provisional_cleanup = self.disposition == NamespaceDisposition::Owned
            && self
                .staged
                .as_ref()
                .is_some_and(|owned| self.allows_provisional_stage(owned));
        if provisional_cleanup {
            let owned = self.staged.as_ref().ok_or_else(|| self.staging_changed())?;
            let held = match self.sealed {
                Some(sealed) => sealed.stat,
                None => stat_fd(owned.file.as_raw_fd())?,
            };
            if held.st_dev != owned.created.st_dev || !Self::provisional_binding(&held, &named) {
                return Err(self.staging_changed());
            }
        } else if !self
            .cleanup_owned
            .as_ref()
            .is_some_and(|owned| same_inode(owned, &named))
        {
            return Err(self.staging_changed());
        }
        // Exchange parks OLD here. Verify its exact retirement version
        // against the name just observed under the checked directory.
        if self.disposition == NamespaceDisposition::Published {
            if let Some(observation) = self.retired_destination.as_ref() {
                observation.verify(&named, &self.destination_path)?;
            }
        }
        let owned = self.staged.as_ref().ok_or_else(|| self.staging_changed())?;
        if !provisional_cleanup && same_inode(&owned.created, &named) {
            let held = stat_fd(owned.file.as_raw_fd())?;
            let require_seal =
                self.strict_cleanup || self.disposition != NamespaceDisposition::Owned;
            // Groups and completed publications may share a visible inode.
            // Their full seal includes each proven own link transition. Compare
            // it with the same stat used to check the current private name.
            if !same_inode(&owned.created, &held)
                || !same_observation(&held, &named)
                || (require_seal
                    && !self
                        .sealed
                        .is_some_and(|seal| same_observation(&seal.stat, &held)))
                || (!self.strict_cleanup
                    && self.disposition == NamespaceDisposition::Owned
                    && held.st_nlink
                        != match owned.origin {
                            StagingObjectOrigin::Allocated => 1,
                            #[cfg(target_os = "linux")]
                            StagingObjectOrigin::Unnamed => return Err(self.staging_changed()),
                            StagingObjectOrigin::Borrowed => owned.created.st_nlink,
                        })
            {
                // An unexpected outside alias can be in SOURCE; unlink would
                // change its nlink/ctime. Groups instead use their full seal
                // and the exact owned -1 transition in abort_blocking.
                return Err(self.staging_changed());
            }
        }
        // Retiring the original creator ends the group's custody and needs
        // the all-member check. Removing this member's own private alias (or
        // retired OLD) changes no published binding or preservation metadata.
        if matches!(
            self.group_private_link,
            Some(group_links::PrivateLink::Anchor)
        ) {
            self.verify_group_links_blocking()?;
        } else {
            self.verify_group_creator_blocking()?;
        }
        if self.group_links.is_some() {
            self.verify_private_cleanup_directory_blocking()?;
            self.observe_staging()?;
        }
        // Mutable private directory children do not invalidate inode ownership.
        // Never recursively delete them: rmdir retains a nonempty artifact.
        unlink_at(
            self.staging_dir_fd.as_raw_fd(),
            &self.temp_name,
            named.st_mode & libc::S_IFMT == libc::S_IFDIR,
        )
        .map_err(|error| self.namespace_mutation_error("unlink staged entry", error))?;
        if let Some(link) = self.group_private_link.take() {
            if let (group_links::PrivateLink::Anchor, Some(links)) = (link, &self.group_links) {
                links
                    .lock()
                    .map_err(|_| RootedFsError::IncompleteStagedGroup)?
                    .retire_anchor();
            }
        }
        Ok(true)
    }
}

#[cfg(not(unix))]
impl RootedFs {
    pub(crate) async fn drain_staging(&self) -> Result<()> {
        Err(RootedFsError::UnsupportedPlatform)
    }
}
