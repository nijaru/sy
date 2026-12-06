//! Creation, privacy, and identity-checked removal of private staging directories.
use super::*;

#[cfg(unix)]
pub(super) fn next_temp_name() -> OsString {
    let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    OsString::from(format!(".sy-stage-{}-{id}", std::process::id()))
}

#[cfg(unix)]
pub(super) fn create_private_staging_dir_at(
    rooted: &RootedFs,
    parent: RawFd,
    component: &OsStr,
    mount: crate::fs_util::namespace::MountCapabilities,
) -> Result<OwnedFd> {
    create_private_dir_at(rooted, parent, component, false, mount)
}

/// Unlike a stage, this directory will later receive its final mode. Remove
/// inherited access ACLs as well as defaults so chmod cannot revive masked ACEs.
#[cfg(unix)]
pub(super) fn create_private_destination_dir_at(
    rooted: &RootedFs,
    parent: RawFd,
    component: &OsStr,
) -> Result<OwnedFd> {
    let mount = RootedFs::mount_for_fd(parent)?;
    create_private_dir_at(rooted, parent, component, true, mount)
}

#[cfg(unix)]
fn create_private_dir_at(
    rooted: &RootedFs,
    parent: RawFd,
    component: &OsStr,
    retained: bool,
    mount: crate::fs_util::namespace::MountCapabilities,
) -> Result<OwnedFd> {
    let name = component_cstring(component)?;
    rooted
        .mount_policy
        .validate(mount, &rooted.root_path.join(component))?;
    let exclusive_stage =
        !retained && rooted.mount_policy.assume_exclusive && !mount.enforces_private_permissions;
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
    // SAFETY: `geteuid` reads effective process credentials without pointers.
    let effective_uid = unsafe { libc::geteuid() };
    if exclusive_stage {
        if created.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(RootedFsError::StagingDirectoryChanged);
        }
    } else {
        validate_created_directory(component, &created, effective_uid)?;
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
    if exclusive_stage {
        return Ok(directory);
    }
    let privacy = make_directory_private(parent, directory.as_raw_fd(), retained);
    #[cfg(target_os = "linux")]
    let privacy = if mount.deferred_unlink_semantics && !mount.requires_writeback_before_publish {
        // FUSE can enable kernel permission checks while synthesizing modes.
        // Verify a change on the empty directory before admitting staged bytes.
        privacy.and_then(|()| verify_fuse_mode_change(directory.as_raw_fd()))
    } else {
        privacy
    };
    if let Err(error) = privacy {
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

#[cfg(target_os = "linux")]
fn verify_fuse_mode_change(fd: RawFd) -> Result<()> {
    let initial = stat_fd(fd)?;
    let original = initial.st_mode & 0o7777;
    let narrowed = original & !libc::S_IRUSR;
    // SAFETY: fd pins the run-created, empty stage directory. Both modes grant
    // access only to its owner, and no stage entry exists yet.
    let changed =
        unsafe { libc::fchmod(fd, narrowed) } == 0 && stat_fd(fd)?.st_mode & 0o7777 == narrowed;
    // SAFETY: same FD and its original verified owner-only mode.
    let restored =
        unsafe { libc::fchmod(fd, original) } == 0 && stat_fd(fd)?.st_mode & 0o7777 == original;
    if !changed || !restored {
        return Err(std::io::Error::new(std::io::ErrorKind::Unsupported,
            "FUSE destination mount cannot enforce private 0700 staging; use ntfs3 or ntfs-3g -o permissions for NTFS, or --assume-exclusive-destination if you exclusively control the volume").into());
    }
    Ok(())
}

#[cfg(unix)]
fn validate_created_directory(
    component: &OsStr,
    created: &libc::stat,
    effective_uid: libc::uid_t,
) -> Result<()> {
    // A mount can synthesize ownership, and a replacement can race mkdirat.
    // In either case lack of ownership must not authorize mutation or cleanup.
    if created.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(RootedFsError::StagingDirectoryChanged);
    }
    if created.st_uid != effective_uid {
        return Err(RootedFsError::PrivateDirectoryOwnerMismatch {
            name: PathBuf::from(component),
            expected_uid: effective_uid,
            actual_uid: created.st_uid,
            mode: directory::mode_bits(created),
        });
    }
    Ok(())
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
pub(super) fn verify_staging_file_group(parent: RawFd, file: &File) -> Result<()> {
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
fn make_directory_private(parent: RawFd, fd: RawFd, _retained: bool) -> Result<()> {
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
    let expected_mode = 0o700 | (initial.st_mode & libc::S_ISGID);
    let mode = initial.st_mode & 0o7777;
    let private_permissions_error = || {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "could not establish private directory permissions: expected mode {expected_mode:#06o} and inherited group, found mode {mode:#06o} (gid {})",
                initial.st_gid
            ),
        )
    };
    if mode & !expected_mode != 0
        || (!cfg!(target_os = "linux") && mode != expected_mode)
        || (parent_metadata.st_mode & libc::S_ISGID != 0
            && initial.st_gid != parent_metadata.st_gid)
    {
        return Err(private_permissions_error().into());
    }

    #[cfg(target_os = "linux")]
    {
        let inherited_default = clear_linux_acl(fd, c"system.posix_acl_default")?;
        let repair_owner = mode != expected_mode;
        if repair_owner && !inherited_default {
            return Err(private_permissions_error().into());
        }
        if _retained || repair_owner {
            clear_linux_acl(fd, c"system.posix_acl_access")?;
        }
        // An inherited default ACL may mask owner bits even on mkdir(0700).
        // Restore only those bits, after ACL removal and only on this new inode.
        // Otherwise avoid chmod: nonmembers can lose inherited setgid.
        if repair_owner {
            let before = stat_fd(fd)?;
            if before.st_mode != initial.st_mode
                || before.st_uid != initial.st_uid
                || before.st_gid != initial.st_gid
            {
                return Err(RootedFsError::StagingDirectoryChanged);
            }
            // SAFETY: fd pins the new directory; expected_mode grants no
            // group/other access and preserves the observed setgid bit.
            if unsafe { libc::fchmod(fd, expected_mode) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
    }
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
pub(super) fn remove_owned_staging_dir_at(
    parent: RawFd,
    staging_dir: RawFd,
    component: &OsStr,
) -> Result<()> {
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn creation_observation_distinguishes_unexpected_owner_from_wrong_type() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = File::open(scratch.path()).unwrap();
        let mut observed = stat_fd(directory.as_raw_fd()).unwrap();
        let euid = observed.st_uid;
        let name = OsStr::new(".sy-stage-example");
        validate_created_directory(name, &observed, euid).unwrap();

        // Model a mount reporting different ownership and fixed mode despite
        // successful mkdirat(0700). Do not require a privileged test mount.
        observed.st_uid ^= 1;
        observed.st_mode = libc::S_IFDIR | 0o777;
        assert!(matches!(
            validate_created_directory(name, &observed, euid),
            Err(RootedFsError::PrivateDirectoryOwnerMismatch {
                name: path,
                expected_uid,
                actual_uid,
                mode: 0o777,
            }) if path == Path::new(name) && expected_uid == euid && actual_uid == observed.st_uid
        ));
        observed.st_mode = libc::S_IFLNK | 0o777;
        assert!(matches!(
            validate_created_directory(name, &observed, euid),
            Err(RootedFsError::StagingDirectoryChanged)
        ));
    }
}

#[cfg(target_os = "linux")]
fn clear_linux_acl(fd: RawFd, name: &std::ffi::CStr) -> Result<bool> {
    let result = unsafe {
        // SAFETY: `fd` is the live staging-directory descriptor and `name` is
        // a NUL-terminated xattr name valid for the duration of this syscall.
        libc::fremovexattr(fd, name.as_ptr())
    };
    if result == 0 {
        return Ok(true);
    }

    let error = std::io::Error::last_os_error();
    let code = error.raw_os_error();
    if code == Some(libc::ENODATA) || code == Some(libc::ENOTSUP) || code == Some(libc::EOPNOTSUPP)
    {
        Ok(false)
    } else {
        Err(error.into())
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn acl_get_fd(fd: libc::c_int) -> *mut std::ffi::c_void;
    fn acl_init(count: libc::c_int) -> *mut std::ffi::c_void;
    fn acl_set_fd(fd: libc::c_int, acl: *mut std::ffi::c_void) -> libc::c_int;
    fn acl_free(object: *mut std::ffi::c_void) -> libc::c_int;
}

#[cfg(target_os = "macos")]
pub(super) fn macos_acl_present(fd: RawFd) -> Result<bool> {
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
            return Ok(false);
        }
        return Err(error.into());
    }
    unsafe {
        // SAFETY: `inherited` was returned by `acl_get_fd` and is freed exactly once.
        acl_free(inherited);
    }
    Ok(true)
}

#[cfg(target_os = "macos")]
fn clear_macos_acl(fd: RawFd) -> Result<()> {
    if !macos_acl_present(fd)? {
        return Ok(());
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
