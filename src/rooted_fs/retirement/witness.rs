//! Surviving names for mounts whose observations expire when a name is retired.
use crate::fs_util::directory_stream::DirectoryStream;
use crate::rooted_fs::{
    component_cstring, open_dir_at, stat_at_optional, stat_fd, Result, RootedFs, RootedFsError,
};
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

// This is an opportunistic rooted lookup, not a mount scan or a reverse-inode
// index. If the second name cannot be proven within these bounds, do not mutate.
const MAX_ENTRIES: usize = 8192;
const MAX_QUEUED_PATH_BYTES: usize = 1024 * 1024;

pub(in crate::rooted_fs) fn is_fuse(fd: RawFd) -> Result<bool> {
    let mut buf = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: fd is held and buf is writable for the complete native result.
    if unsafe { libc::fstatfs(fd, buf.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: successful fstatfs populated the zero-initialized buffer.
    let kind = unsafe { buf.assume_init() }.f_type;
    Ok(i128::from(kind) == i128::from(libc::FUSE_SUPER_MAGIC))
}

fn mount_id(fd: RawFd) -> Result<u64> {
    let mut buf = std::mem::MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: fd is held, c"" is a valid empty pathname for AT_EMPTY_PATH,
    // and buf is writable for the complete native statx response.
    if unsafe {
        libc::syscall(
            libc::SYS_statx,
            fd,
            c"".as_ptr(),
            libc::AT_EMPTY_PATH,
            libc::STATX_MNT_ID,
            buf.as_mut_ptr(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: successful statx populated the zero-initialized response.
    let stat = unsafe { buf.assume_init() };
    if stat.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot verify hardlink retirement mount identity",
        )
        .into());
    }
    Ok(stat.stx_mnt_id)
}

// Observation must not query/poison the mutation catalogue for unrelated
// directories. Only the declared current root and ordinary no-follow
// descendants can provide witness observations, never mutation authority.
fn open_read_directory(rooted: &RootedFs, directory: &Path) -> Result<OwnedFd> {
    let mut current = rooted.root_fd.try_clone()?;
    for component in directory.components() {
        let Component::Normal(name) = component else {
            return Err(RootedFsError::InvalidRelativePath);
        };
        current = open_dir_at(current.as_raw_fd(), name)?;
    }
    Ok(current)
}

pub(in crate::rooted_fs) struct Witness {
    rooted: RootedFs,
    path: PathBuf,
    parent: OwnedFd,
    file: File,
    mount: u64,
}

impl Witness {
    pub(in crate::rooted_fs) fn observe(&self) -> Result<libc::stat> {
        if self.rooted.is_source_authority() {
            self.rooted.verify_source_root_path_blocking()?;
        } else {
            self.rooted.verify_root_path_blocking()?;
        }
        let directory = self
            .path
            .parent()
            .ok_or(RootedFsError::InvalidRelativePath)?;
        let rebound = open_read_directory(&self.rooted, directory)?;
        let current = stat_fd(rebound.as_raw_fd())?;
        let original = stat_fd(self.parent.as_raw_fd())?;
        if !super::super::staging::same_inode(&current, &original)
            || mount_id(rebound.as_raw_fd())? != self.mount
        {
            return Err(RootedFsError::RetirementWitnessChanged(self.path.clone()));
        }
        let leaf = self
            .path
            .file_name()
            .ok_or(RootedFsError::InvalidRelativePath)?;
        let named = open_observation(&rebound, leaf)?;
        let held = stat_fd(self.file.as_raw_fd())?;
        if mount_id(named.as_raw_fd())? != self.mount
            || !super::super::staging::same_observation(&stat_fd(named.as_raw_fd())?, &held)
        {
            return Err(RootedFsError::RetirementWitnessChanged(self.path.clone()));
        }
        Ok(held)
    }

    pub(in crate::rooted_fs) fn find(
        rooted: &RootedFs,
        retiring: &Path,
        parent: &OwnedFd,
        expected: &libc::stat,
    ) -> Result<Self> {
        let directory = retiring
            .parent()
            .ok_or(RootedFsError::InvalidRelativePath)?;
        let retiring_parent = stat_fd(parent.as_raw_fd())?;
        let mount = mount_id(parent.as_raw_fd())?;
        // The leaf can itself be a file bind mount. It is not safe to treat
        // that alternate directory address as a regular name in this mount.
        let retiring_pin = open_observation(
            parent,
            retiring
                .file_name()
                .ok_or(RootedFsError::InvalidRelativePath)?,
        )?;
        if mount_id(retiring_pin.as_raw_fd())? != mount {
            return Err(RootedFsError::RetirementWitnessUnavailable(
                retiring.to_path_buf(),
            ));
        }
        let mut search = Search {
            rooted,
            expected,
            mount,
            budget: MAX_ENTRIES,
        };
        let leaf = retiring
            .file_name()
            .ok_or(RootedFsError::InvalidRelativePath)?;
        if let Some(witness) = search.visit(directory, parent, Some(leaf), |_| {})? {
            return Ok(witness);
        }

        // Escalate only within the declared root on the retiring mount. Do
        // not follow links or walk a different mounted filesystem.
        let mut scope = directory;
        while let Some(up) = scope.parent() {
            let held = open_read_directory(rooted, up)?;
            if mount_id(held.as_raw_fd())? != mount {
                break;
            }
            scope = up;
        }
        let mut pending = VecDeque::from([scope.to_path_buf()]);
        let mut queued_bytes = scope.as_os_str().as_bytes().len();
        while let Some(current) = pending.pop_front() {
            queued_bytes -= current.as_os_str().as_bytes().len();
            if search.budget == 0 {
                break;
            }
            let held = match open_read_directory(rooted, &current) {
                Ok(value) => value,
                Err(RootedFsError::Io(error)) if unsearchable(&error) => continue,
                Err(error) => return Err(error),
            };
            let parent_stat = stat_fd(held.as_raw_fd())?;
            if parent_stat.st_dev != expected.st_dev || mount_id(held.as_raw_fd())? != mount {
                continue;
            }
            let retiring_name = (parent_stat.st_ino == retiring_parent.st_ino).then_some(leaf);
            let found = search.visit(&current, &held, retiring_name, |child| {
                let len = child.as_os_str().as_bytes().len();
                if len <= MAX_QUEUED_PATH_BYTES - queued_bytes {
                    queued_bytes += len;
                    pending.push_back(child);
                }
            });
            match found {
                Ok(Some(witness)) => return Ok(witness),
                Ok(None) => {}
                Err(RootedFsError::Io(error)) if unsearchable(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Err(RootedFsError::RetirementWitnessUnavailable(
            retiring.to_path_buf(),
        ))
    }
}

struct Search<'a> {
    rooted: &'a RootedFs,
    expected: &'a libc::stat,
    mount: u64,
    budget: usize,
}

impl Search<'_> {
    fn visit(
        &mut self,
        directory: &Path,
        parent: &OwnedFd,
        retiring_name: Option<&OsStr>,
        mut queue: impl FnMut(PathBuf),
    ) -> Result<Option<Witness>> {
        let names = DirectoryStream::open(parent.as_raw_fd())?;
        let mut saw_retiring_name = retiring_name.is_none();
        let mut candidate = None;
        for leaf in names.take(self.budget) {
            self.budget -= 1;
            let leaf = leaf?;
            // A different spelling is not proof of a different native name. In
            // the same parent both entries must occur separately in readdir.
            if Some(leaf.as_os_str()) == retiring_name {
                saw_retiring_name = true;
                if candidate.is_some() {
                    return Ok(candidate);
                }
                continue;
            }
            let path = directory.join(&leaf);
            if is_internal_name(&leaf) {
                continue;
            }
            let Some(named) = stat_at_optional(parent.as_raw_fd(), &leaf)? else {
                continue;
            };
            if named.st_dev != self.expected.st_dev {
                continue;
            }
            if named.st_mode & libc::S_IFMT == libc::S_IFDIR {
                queue(path);
                continue;
            }
            if candidate.is_some()
                || !super::super::staging::same_observation(&named, self.expected)
            {
                continue;
            }
            let file = match open_observation(parent, &leaf) {
                Ok(file) => file,
                Err(RootedFsError::Io(error)) if unsearchable(&error) => continue,
                Err(error) => return Err(error),
            };
            // A file bind mount may have the same dev, inode, and apparent
            // parent but does not prove the existence of a separate hardlink.
            if mount_id(file.as_raw_fd())? != self.mount {
                continue;
            }
            let witness = Witness {
                rooted: self.rooted.clone(),
                path,
                parent: parent.try_clone()?,
                file,
                mount: self.mount,
            };
            let held = witness.observe()?;
            if super::super::staging::same_observation(&held, self.expected) {
                if saw_retiring_name {
                    return Ok(Some(witness));
                }
                candidate = Some(witness);
            }
        }
        Ok(None)
    }
}

fn open_observation(parent: &OwnedFd, leaf: &OsStr) -> Result<File> {
    let name = component_cstring(leaf)?;
    // SAFETY: parent is held and name is a live single component. O_PATH
    // holds the witness without creating a data open on the FUSE server.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: openat returned one new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn unsearchable(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOENT | libc::EACCES | libc::EPERM | libc::ENOTDIR | libc::ELOOP)
    )
}

fn is_internal_name(leaf: &OsStr) -> bool {
    let name = leaf.as_bytes();
    name.starts_with(b".sy-stage-") || name.starts_with(b".fuse_hidden")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn revalidates_a_cross_parent_witness_after_retiring_the_original_name() {
        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path();
        fs::create_dir(base.join("left")).unwrap();
        fs::create_dir(base.join("right")).unwrap();
        fs::write(base.join("left/removed"), b"same bytes").unwrap();
        fs::hard_link(base.join("left/removed"), base.join("right/retained")).unwrap();
        let rooted = RootedFs::open_blocking(base.to_owned()).unwrap();
        let path = Path::new("left/removed");
        let (parent, leaf) = rooted.open_parent_blocking(path).unwrap();
        let before = stat_at_optional(parent.as_raw_fd(), &leaf)
            .unwrap()
            .unwrap();
        let witness = Witness::find(&rooted, path, &parent, &before).unwrap();
        assert_eq!(witness.path, Path::new("right/retained"));
        fs::remove_file(base.join("left/removed")).unwrap();
        let after = witness.observe().unwrap();
        assert_eq!(after.st_ino, before.st_ino);
        assert_eq!(after.st_nlink, 1);
        fs::rename(base.join("right"), base.join("moved")).unwrap();
        fs::create_dir(base.join("right")).unwrap();
        assert!(witness.observe().is_err());
        assert_eq!(
            fs::read(base.join("moved/retained")).unwrap(),
            b"same bytes"
        );
    }

    #[test]
    fn never_uses_outside_or_staging_names_as_a_witness() {
        let fixture = tempfile::tempdir().unwrap();
        let base = fixture.path();
        let scope = base.join("scope");
        fs::create_dir(&scope).unwrap();
        fs::write(scope.join("kept"), b"same bytes").unwrap();
        fs::write(scope.join("unrelated"), b"same bytes").unwrap();
        fs::hard_link(scope.join("kept"), base.join("outside")).unwrap();
        fs::hard_link(scope.join("kept"), scope.join(".fuse_hidden123")).unwrap();
        let rooted = RootedFs::open_blocking(scope.clone()).unwrap();
        let path = Path::new("kept");
        let (parent, leaf) = rooted.open_parent_blocking(path).unwrap();
        let before = stat_at_optional(parent.as_raw_fd(), &leaf)
            .unwrap()
            .unwrap();
        assert!(matches!(
            Witness::find(&rooted, path, &parent, &before),
            Err(RootedFsError::RetirementWitnessUnavailable(_))
        ));
        assert_eq!(fs::read(scope.join(path)).unwrap(), b"same bytes");
        assert_eq!(fs::read(base.join("outside")).unwrap(), b"same bytes");
    }
}
