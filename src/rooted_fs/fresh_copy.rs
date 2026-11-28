//! Fresh byte strategies retain the ordinary namespace/publication owner.
use super::*;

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
            if size < MIN_CLONE_SIZE || self.fresh_clone_disabled.load(Ordering::Relaxed) {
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
            Self::Bytes(staged) => {
                let rooted = &staged.namespace.rooted;
                crate::endpoint::local::copy_fresh_native_file_blocking(
                    source,
                    &mut staged.file,
                    size,
                    &rooted.fresh_clone_disabled,
                    &rooted.fresh_clone_probe,
                )
                .map_err(Into::into)
            }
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

#[cfg(target_os = "macos")]
const MIN_CLONE_SIZE: u64 = 64 * 1024;

#[cfg(target_os = "macos")]
fn clean_clone_source(file: &File, size: u64, stage: RawFd) -> Result<bool> {
    if size < MIN_CLONE_SIZE {
        return Ok(false);
    }
    let stat = stat_fd(file.as_raw_fd())?;
    if stat.st_flags != 0 || stat.st_dev != stat_fd(stage)?.st_dev {
        return Ok(false);
    }
    // SAFETY: file is held, and a null buffer with zero length queries size.
    if unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0, 0) } != 0 {
        return Ok(false);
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
        return Ok(std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT));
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
    Ok(result == -1 && error == libc::EINVAL)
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
        use std::sync::atomic::Ordering::Relaxed;
        if size < MIN_CLONE_SIZE || namespace.rooted.fresh_clone_disabled.load(Relaxed) {
            return Ok(Err(namespace));
        }
        let eligible = clean_clone_source(source, size, namespace.staging_dir_fd.as_raw_fd());
        let eligible = match eligible {
            Ok(value) => value,
            Err(error) => return Err(namespace.abort_after(error)),
        };
        if !eligible || namespace.parent_is_setgid {
            return Ok(Err(namespace));
        }
        let probe = Arc::clone(&namespace.rooted.fresh_clone_probe);
        let _guard = match probe.lock() {
            Ok(guard) => guard,
            Err(_) => {
                return Err(namespace
                    .abort_after(std::io::Error::other("fresh clone probe lock poisoned").into()))
            }
        };
        if namespace.rooted.fresh_clone_disabled.load(Relaxed) {
            return Ok(Err(namespace));
        }
        Self::clone_into(namespace, parent, leaf, size)
    }

    // The production caller has proved metadata eligibility and acquired the
    // per-root probe gate. Keep the native allocation independently testable on
    // macOS hosts which attach provenance xattrs to every newly created fixture.
    fn clone_into(
        mut namespace: RootedNamespaceTransaction,
        parent: RawFd,
        leaf: &OsStr,
        size: u64,
    ) -> Result<std::result::Result<Self, RootedNamespaceTransaction>> {
        use std::sync::atomic::Ordering::Relaxed;
        // libc exposes clonefileat but not the flags in the pinned version.
        // Values from the macOS SDK's <sys/clonefile.h>.
        const CLONE_NOFOLLOW: u32 = 0x0001;
        const CLONE_NOOWNERCOPY: u32 = 0x0002;
        let src = component_cstring(leaf)?;
        let dst = component_cstring(&namespace.temp_name)?;
        // SAFETY: both parent descriptors and NUL-terminated single components
        // are held for this call. The OS exclusively creates the private leaf.
        let result = unsafe {
            libc::clonefileat(
                parent,
                src.as_ptr(),
                namespace.staging_dir_fd.as_raw_fd(),
                dst.as_ptr(),
                CLONE_NOFOLLOW | CLONE_NOOWNERCOPY,
            )
        };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::EXDEV)) {
                namespace.rooted.fresh_clone_disabled.store(true, Relaxed);
            }
            if matches!(
                error.raw_os_error(),
                Some(libc::ENOTSUP | libc::EXDEV | libc::EINVAL | libc::EACCES | libc::EPERM)
            ) {
                return Ok(Err(namespace));
            }
            return Err(namespace.abort_after(error.into()));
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
            let name = component_cstring(&namespace.temp_name)?;
            // SAFETY: this owner created the exclusive name in the held private
            // directory. Same-user manipulation of private staging is excluded.
            if unsafe { libc::unlinkat(namespace.staging_dir_fd.as_raw_fd(), name.as_ptr(), 0) }
                != 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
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
