//! Fresh byte strategies retain the ordinary namespace/publication owner.
use super::*;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::endpoint::local::{clone_can_fallback, clone_mount_unsupported};

pub(crate) enum FreshLocalFile {
    Bytes(RootedStagedFile),
    #[cfg(target_os = "macos")]
    Clone(PendingClone),
}

impl RootedFs {
    pub(crate) fn begin_fresh_local_file_blocking(
        &self,
        relative: &RelativePath,
        expected: ExpectedDestination,
        source_root: &Self,
        source_path: &RelativePath,
        source: &File,
        size: u64,
    ) -> Result<FreshLocalFile> {
        #[cfg(target_os = "macos")]
        {
            if size < MIN_CLONE_SIZE {
                return self
                    .begin_local_staged_file_blocking(relative, expected)
                    .map(FreshLocalFile::Bytes);
            }
            let (parent, leaf) = source_root.open_parent_blocking(source_path.as_path())?;
            FreshLocalFile::new(
                self.begin_local_namespace_blocking(relative, expected)?,
                parent.as_raw_fd(),
                &leaf,
                source,
                size,
            )
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (source_root, source_path, source, size);
            self.begin_local_staged_file_blocking(relative, expected)
                .map(FreshLocalFile::Bytes)
        }
    }
}

impl FreshLocalFile {
    pub(super) fn new(
        namespace: RootedNamespaceTransaction,
        parent: RawFd,
        leaf: &OsStr,
        source: &File,
        size: u64,
    ) -> Result<Self> {
        #[cfg(target_os = "macos")]
        let namespace = match PendingClone::try_create(namespace, parent, leaf, source, size)? {
            Ok(cloned) => return Ok(Self::Clone(cloned)),
            Err(namespace) => namespace,
        };
        #[cfg(not(target_os = "macos"))]
        let _ = (parent, leaf, source, size);
        RootedFs::create_regular_stage(namespace).map(Self::Bytes)
    }

    pub(crate) fn copy_bytes(&mut self, source: &File, size: u64) -> Result<u64> {
        let result = match self {
            Self::Bytes(staged) => copy_fresh_bytes(source, staged, size),
            #[cfg(target_os = "macos")]
            Self::Clone(_) => Ok(size),
        };
        #[cfg(test)]
        match self {
            Self::Bytes(staged) => staged
                .namespace
                .rooted
                .pause_mutation(PublicationPausePoint::AfterFreshCopy),
            #[cfg(target_os = "macos")]
            Self::Clone(cloned) => cloned
                .namespace
                .as_ref()
                .expect("pending clone owns namespace")
                .rooted
                .pause_mutation(PublicationPausePoint::AfterFreshCopy),
        }
        result
    }

    /// Caller must finish its SOURCE observation and close SOURCE first.
    pub(crate) fn into_staged(self) -> Result<RootedStagedFile> {
        match self {
            Self::Bytes(staged) => Ok(staged),
            #[cfg(target_os = "macos")]
            Self::Clone(cloned) => cloned.open(),
        }
    }

    pub(crate) fn abort(self) -> Result<()> {
        match self {
            Self::Bytes(staged) => staged.abort(),
            #[cfg(target_os = "macos")]
            Self::Clone(mut cloned) => cloned.abort(),
        }
    }
}

// Keep the same minimum for Linux descriptor cloning and macOS name cloning.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MIN_CLONE_SIZE: u64 = 64 * 1024;

#[cfg(any(target_os = "linux", target_os = "macos"))]
type MountPair = (libc::dev_t, libc::dev_t);

#[cfg(any(target_os = "linux", target_os = "macos"))]
static UNSUPPORTED_CLONE_PAIRS: [std::sync::OnceLock<MountPair>; 8] =
    [const { std::sync::OnceLock::new() }; 8];

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl RootedFs {
    fn clone_pair_unsupported(&self, pair: MountPair) -> bool {
        // This root's flag indicates that it has encountered an unsupported
        // pair before. The exact pair, never the flag alone, decides fallback.
        self.fresh_clone_disabled.load(Ordering::Relaxed)
            && UNSUPPORTED_CLONE_PAIRS
                .iter()
                .any(|slot| slot.get() == Some(&pair))
    }

    fn remember_unsupported_clone_pair(&self, pair: MountPair) {
        // Use the existing per-root gate only for best-effort cold updates.
        // The hints carry no file custody or synchronization guarantees.
        if let Ok(_guard) = self.fresh_clone_probe.try_lock() {
            for slot in &UNSUPPORTED_CLONE_PAIRS {
                if slot.get_or_init(|| pair) == &pair {
                    self.fresh_clone_disabled.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
    }
}

fn copy_fresh_bytes(source: &File, staged: &mut RootedStagedFile, size: u64) -> Result<u64> {
    #[cfg(target_os = "linux")]
    if size >= MIN_CLONE_SIZE {
        use crate::endpoint::local::try_clone_native_file;
        use std::io::Seek;
        let rooted = &staged.namespace.rooted;
        let stage = staged
            .namespace
            .staged
            .as_ref()
            .expect("fresh stage is registered");
        let pair = (stat_fd(source.as_raw_fd())?.st_dev, stage.created.st_dev);
        if !rooted.clone_pair_unsupported(pair) {
            match try_clone_native_file(source, &staged.file) {
                Ok(()) => return Ok(staged.file.metadata()?.len()),
                Err(error) if clone_can_fallback(&error) => {
                    if clone_mount_unsupported(&error) {
                        rooted.remember_unsupported_clone_pair(pair);
                    }
                    staged.file.set_len(0)?;
                    staged.file.rewind()?;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    crate::endpoint::local::copy_fresh_native_file_blocking(source, &mut staged.file, size)
        .map_err(Into::into)
}

#[cfg(target_os = "macos")]
fn clean_clone_source(file: &File, size: u64, stage: RawFd) -> Result<Option<MountPair>> {
    if size < MIN_CLONE_SIZE {
        return Ok(None);
    }
    let stat = stat_fd(file.as_raw_fd())?;
    let pair = (stat.st_dev, stat_fd(stage)?.st_dev);
    if stat.st_flags != 0 || pair.0 != pair.1 {
        return Ok(None);
    }
    // SAFETY: file is held, and a null buffer with zero length queries size.
    if unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0, 0) } != 0 {
        return Ok(None);
    }
    // ACLs are separate from listxattr on macOS. Failure to prove absence also
    // selects the byte-only strategy, independently of the optional ACL feature.
    extern "C" {
        fn acl_get_fd(fd: libc::c_int) -> *mut libc::c_void;
        fn acl_free(object: *mut libc::c_void) -> libc::c_int;
    }
    // SAFETY: file owns a live descriptor; the returned ACL is owned below.
    let acl = unsafe { acl_get_fd(file.as_raw_fd()) };
    if acl.is_null() {
        return Ok(
            (std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT)).then_some(pair),
        );
    }
    extern "C" {
        fn acl_get_entry(
            acl: *mut libc::c_void,
            id: libc::c_int,
            entry: *mut *mut libc::c_void,
        ) -> libc::c_int;
    }
    let mut entry = std::ptr::null_mut();
    errno::set_errno(errno::Errno(0));
    // SAFETY: acl is live; entry is a writable out parameter.
    let result = unsafe { acl_get_entry(acl, 0, &mut entry) };
    let error = errno::errno().0;
    // SAFETY: free the allocation exactly once after its last use.
    unsafe { acl_free(acl) };
    // macOS uses -1/EINVAL for exhaustion, including the first entry of an
    // empty ACL (acl_get_entry(3)); an ACE or other failure selects byte copy.
    Ok((result == -1 && error == libc::EINVAL).then_some(pair))
}

/// clonefileat allocates a name exclusively, but provides no descriptor. This
/// short-lived owner may only open it AFTER SOURCE closes, or unlink that exact
/// created name inside our private 0700 directory. It never publishes.
#[cfg(target_os = "macos")]
pub(crate) struct PendingClone {
    namespace: Option<RootedNamespaceTransaction>,
    size: u64,
    owns_name: bool,
}

#[cfg(target_os = "macos")]
impl PendingClone {
    fn try_create(
        mut namespace: RootedNamespaceTransaction,
        parent: RawFd,
        leaf: &OsStr,
        source: &File,
        size: u64,
    ) -> Result<std::result::Result<Self, RootedNamespaceTransaction>> {
        if namespace.parent_is_setgid || !namespace.mount.enforces_private_permissions {
            return Ok(Err(namespace));
        }
        let eligible = clean_clone_source(source, size, namespace.staging_dir_fd.as_raw_fd());
        let pair = match eligible {
            Ok(Some(pair)) if !namespace.rooted.clone_pair_unsupported(pair) => pair,
            Ok(_) => return Ok(Err(namespace)),
            Err(error) => return Err(namespace.abort_after(error)),
        };
        Self::clone_into(namespace, parent, leaf, size, pair)
    }

    // Keep the native allocation independently testable on macOS hosts which
    // attach provenance xattrs to every newly created fixture.
    fn clone_into(
        mut namespace: RootedNamespaceTransaction,
        parent: RawFd,
        leaf: &OsStr,
        size: u64,
        pair: MountPair,
    ) -> Result<std::result::Result<Self, RootedNamespaceTransaction>> {
        // libc exposes clonefileat but not the flags in the pinned version.
        // Values from the macOS SDK's <sys/clonefile.h>.
        const CLONE_NOFOLLOW: u32 = 0x0001;
        const CLONE_NOOWNERCOPY: u32 = 0x0002;
        let result = with_component(leaf, |src| {
            with_component(&namespace.temp_name, |dst| {
                // SAFETY: both parent descriptors and NUL-terminated single
                // components are held. The OS exclusively creates the private leaf.
                let result = unsafe {
                    libc::clonefileat(
                        parent,
                        src.as_ptr(),
                        namespace.staging_dir_fd.as_raw_fd(),
                        dst.as_ptr(),
                        CLONE_NOFOLLOW | CLONE_NOOWNERCOPY,
                    )
                };
                Ok((result != 0).then(std::io::Error::last_os_error))
            })
        });
        match result {
            Ok(None) => {}
            Ok(Some(error)) if clone_can_fallback(&error) => {
                if clone_mount_unsupported(&error) {
                    namespace.rooted.remember_unsupported_clone_pair(pair);
                }
                // The next strategy creates its own O_EXCL inode. An unexpected
                // existing leaf cannot be opened or written as a byte fallback.
                return Ok(Err(namespace));
            }
            Ok(Some(error)) => return Err(namespace.abort_after(error.into())),
            Err(error) => return Err(namespace.abort_after(error)),
        }
        Ok(Ok(Self {
            namespace: Some(namespace),
            size,
            owns_name: true,
        }))
    }

    fn remove_name(&mut self) -> Result<()> {
        if self.owns_name {
            let namespace = self
                .namespace
                .as_ref()
                .expect("pending clone owns namespace");
            namespace.verify_private_cleanup_directory_blocking()?;
            unlink_at(
                namespace.staging_dir_fd.as_raw_fd(),
                &namespace.temp_name,
                false,
            )?;
            self.owns_name = false;
        }
        Ok(())
    }

    fn abort(&mut self) -> Result<()> {
        let removed = self.remove_name();
        let Some(mut namespace) = self.namespace.take() else {
            return removed;
        };
        match removed {
            Ok(()) => namespace.abort(),
            Err(error) => Err(namespace.abort_after(error)),
        }
    }

    fn open(mut self) -> Result<RootedStagedFile> {
        let result = (|| {
            let namespace = self
                .namespace
                .as_mut()
                .expect("pending clone owns namespace");
            // O_RDONLY can open a read-only cloned source and suffices for
            // fchmod/futimens. We never write clone bytes after SOURCE closes.
            let file = open_file_at(namespace.staging_dir_fd.as_raw_fd(), &namespace.temp_name)?;
            let stat = stat_fd(file.as_raw_fd())?;
            if stat.st_mode & libc::S_IFMT != libc::S_IFREG
                || stat.st_nlink != 1
                || u64::try_from(stat.st_size).ok() != Some(self.size)
            {
                return Err(RootedFsError::StagingEntryChanged(
                    namespace.destination_path.clone(),
                ));
            }
            namespace.register_observed_staging(&file, stat)?;
            namespace.staged.as_mut().expect("registered above").origin =
                staging::StagingObjectOrigin::Allocated;
            namespace.verify_private_cleanup_directory_blocking()?;
            // Byte copying creates current timestamps when time preservation is
            // off. Do not accidentally preserve clonefileat's SOURCE mtime.
            // Requested exact times are applied by the ordinary finalizer.
            let now = [libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_NOW,
            }; 2];
            // SAFETY: file owns the private inode; now holds two valid times.
            if unsafe { libc::futimens(file.as_raw_fd(), now.as_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(file)
        })();
        match result {
            Ok(file) => {
                self.owns_name = false;
                Ok(RootedStagedFile {
                    file,
                    namespace: self.namespace.take().expect("pending clone owns namespace"),
                })
            }
            Err(operation) => match self.abort() {
                Ok(()) => Err(operation),
                Err(abort) => Err(RootedFsError::StagingOperationAbortFailed {
                    operation: operation.to_string(),
                    abort: abort.to_string(),
                }),
            },
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for PendingClone {
    fn drop(&mut self) {
        if self.namespace.is_some() {
            let _ = self.abort();
        }
    }
}

#[cfg(test)]
#[path = "fresh_copy_tests.rs"]
mod tests;
