//! Bound the native mount frontier, not the number of pruned descendants.
use super::*;

pub(in crate::rooted_fs) fn single_view(root: RawFd, expected: NativeObjectKey) -> Result<bool> {
    if object_key(root, None)? != Some(expected) {
        return Ok(false);
    }
    let address = physical_address(root)?;
    let projected = source_observations::operator::directory_at(libc::AT_FDCWD, &address)?;
    if object_key(projected.as_raw_fd(), None)? != Some(expected) {
        return Ok(false);
    }
    drop(projected);
    // A hard cap makes mount-table churn/size an explicit capability refusal,
    // not an unbounded allocation. No filesystem statistics need refreshing.
    const MAX_MOUNTS: usize = 4096;
    // SAFETY: a null buffer with zero size requests only the mount count.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let capacity = usize::try_from(count)
        .ok()
        .and_then(|count| count.checked_add(1));
    let Some(capacity) = capacity.filter(|count| *count <= MAX_MOUNTS) else {
        return Ok(false);
    };
    let mut mounts = Vec::with_capacity(capacity);
    mounts.resize_with(capacity, MaybeUninit::<libc::statfs>::zeroed);
    let bytes = i32::try_from(capacity * std::mem::size_of::<libc::statfs>())
        .map_err(|_| std::io::Error::other("mount frontier is too large"))?;
    // SAFETY: mounts owns capacity aligned writable statfs slots; bytes is its
    // checked byte extent. Only the returned initialized prefix is inspected.
    let count = unsafe { libc::getfsstat(mounts.as_mut_ptr().cast(), bytes, libc::MNT_NOWAIT) };
    if count < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let count = usize::try_from(count).map_err(|_| std::io::Error::other("invalid mount count"))?;
    if count >= capacity {
        return Ok(false);
    }
    let root_path = Path::new(&address);
    for mount in mounts.into_iter().take(count) {
        // SAFETY: slots were zeroed; getfsstat filled this returned prefix.
        let mount = unsafe { mount.assume_init() };
        let name = mount.f_mntonname.map(|byte| byte as u8);
        let name = std::ffi::CStr::from_bytes_until_nul(&name)
            .map_err(|_| std::io::Error::other("unterminated mount point"))?;
        let point = Path::new(OsStr::from_bytes(name.to_bytes()));
        if !point.is_absolute() {
            return Ok(false);
        }
        let (Some(parent), Some(name)) = (point.parent(), point.file_name()) else {
            continue;
        };
        // The final component itself can be a firmlink (for example
        // /usr/local). Qualify its complete native non-firmlinked address too;
        // physicalizing only /usr then appending local would miss that view.
        let mounted =
            match source_observations::operator::directory_at(libc::AT_FDCWD, point.as_os_str()) {
                Ok(mounted) => mounted,
                Err(RootedFsError::Io(error)) if !descriptor_exhausted(&error) => return Ok(false),
                Err(error) => return Err(error),
            };
        let mut current = MaybeUninit::<libc::statfs>::zeroed();
        // SAFETY: mounted is held and current owns writable statfs storage.
        if unsafe { libc::fstatfs(mounted.as_raw_fd(), current.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: successful fstatfs initialized current.
        let current = unsafe { current.assume_init() };
        // SAFETY: Darwin fsid_t has two initialized i32 values and no padding.
        // Both pointers refer to live values for exactly that type's size.
        if unsafe {
            libc::memcmp(
                (&current.f_fsid as *const libc::fsid_t).cast(),
                (&mount.f_fsid as *const libc::fsid_t).cast(),
                std::mem::size_of::<libc::fsid_t>(),
            )
        } != 0
        {
            return Ok(false);
        }
        let mounted_address = PathBuf::from(physical_address(mounted.as_raw_fd())?);
        // Group publication already holds its anchor and current member
        // stages. The mounted root and attachment parent need not coexist.
        drop(mounted);
        if mounted_address != root_path && mounted_address.starts_with(root_path) {
            return Ok(false);
        }
        // Also qualify the covered attachment's parent. The mounted root may
        // expose a different physical-volume address than its attachment.
        let parent =
            match source_observations::operator::directory_at(libc::AT_FDCWD, parent.as_os_str()) {
                Ok(parent) => parent,
                Err(RootedFsError::Io(error)) if !descriptor_exhausted(&error) => return Ok(false),
                Err(error) => return Err(error),
            };
        let attachment = PathBuf::from(physical_address(parent.as_raw_fd())?).join(name);
        if attachment != root_path && attachment.starts_with(root_path) {
            return Ok(false);
        }
    }
    Ok(physical_address(root)? == address && object_key(root, None)? == Some(expected))
}

fn descriptor_exhausted(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_mount_frontier_qualifies_an_ordinary_held_directory() {
        let fixture = tempfile::tempdir().unwrap();
        let root = File::open(fixture.path()).unwrap();
        let object = object_key(root.as_raw_fd(), None).unwrap().unwrap();
        assert!(single_view(root.as_raw_fd(), object).unwrap());
        let mut wrong = object;
        wrong.0[16] ^= 1;
        assert!(!single_view(root.as_raw_fd(), wrong).unwrap());
    }
}
