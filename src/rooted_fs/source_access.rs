//! Direct SOURCE operations through a held root. Discovery is a candidate,
//! never a historical catalogue or permission to mutate the destination.
use super::*;
mod beneath;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::sync::atomic::{AtomicBool, AtomicU8};

/// Constant-size run lifetime and optional selected-link binding. Clones share
/// cutoff; starting a retry creates fresh lifetime state around the held root.
#[derive(Debug, Default)]
pub(super) struct SourceState {
    pub(super) selected_link: Option<Arc<SelectedSourceLink>>,
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) failed: AtomicU8,
    pub(super) session: AtomicBool,
}

impl SourceState {
    pub(super) const RACE: u8 = 1;
    pub(super) const TERMINAL: u8 = 2;
    pub(super) const ROOT_CHANGED: u8 = 3;
}

/// Strict stat snapshot for one actual read window. Access time is deliberately
/// excluded because reading SOURCE can update it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct NativeObservation {
    binding: (u64, u64, u64),
    attributes: [u64; 5],
    times_and_size: [i64; 5],
    #[cfg(target_os = "macos")]
    flags: u32,
}
impl NativeObservation {
    #[allow(clippy::unnecessary_cast)] // Native libc widths differ.
    pub(super) fn from_stat(stat: &libc::stat) -> Result<Self> {
        Ok(Self {
            binding: (
                stat.st_dev as u64,
                stat.st_ino as u64,
                (stat.st_mode & libc::S_IFMT) as u64,
            ),
            attributes: [
                stat.st_mode as u64,
                stat.st_nlink as u64,
                stat.st_uid as u64,
                stat.st_gid as u64,
                stat.st_rdev as u64,
            ],
            times_and_size: [
                stat.st_size as i64,
                stat.st_mtime as i64,
                stat.st_mtime_nsec as i64,
                stat.st_ctime as i64,
                stat.st_ctime_nsec as i64,
            ],
            #[cfg(target_os = "macos")]
            flags: stat.st_flags,
        })
    }
    pub(super) fn same_binding(self, other: Self) -> bool {
        self.binding == other.binding
    }
}

/// Only an explicitly selected file link may resolve outside the tree root.
/// Hold its target parent; retain the selected link for final unlink checks.
#[derive(Debug)]
pub(super) struct SelectedSourceLink {
    pub(super) name: OsString,
    pub(super) target: PathBuf,
    pub(super) named: NativeObservation,
    pub(super) parent: OwnedFd,
    pub(super) leaf: OsString,
}

fn source_read_race(error: RootedFsError, path: &Path) -> RootedFsError {
    match error {
        RootedFsError::Io(ref io)
            if matches!(
                io.raw_os_error(),
                Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
            ) =>
        {
            RootedFsError::SourceBindingChanged(path.to_path_buf())
        }
        error => error,
    }
}

pub(super) fn target_at(parent: RawFd, name: &OsStr) -> Result<PathBuf> {
    let name = component_cstring(name)?;
    let mut bytes = vec![0u8; 64 * 1024];
    // SAFETY: held parent, live C pathname and writable output buffer.
    let length = unsafe {
        libc::readlinkat(
            parent,
            name.as_ptr(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        )
    };
    if length < 0 {
        return Err(io::Error::last_os_error().into());
    }
    if length as usize == bytes.len() {
        return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG).into());
    }
    bytes.truncate(length as usize);
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

impl RootedFs {
    pub(crate) fn mark_source_session(&self) {
        self.source.session.store(true, Ordering::Release);
    }

    pub(crate) fn is_source_authority(&self) -> bool {
        // A read-only PUSH preview still observes DESTINATION versions.
        self.source.session.load(Ordering::Acquire) || self.source_path_continuity
    }

    pub(crate) fn source_run_cancellation(&self) -> Result<Arc<AtomicBool>> {
        self.check_source_run()?;
        Ok(self.source.cancelled.clone())
    }
    pub(crate) fn retire_failed_source_run_blocking(&self, source_race: bool) -> Result<()> {
        self.source.failed.store(
            if source_race {
                SourceState::RACE
            } else {
                SourceState::TERMINAL
            },
            Ordering::Release,
        );
        Ok(())
    }
    pub(crate) fn next_source_run_blocking(&self) -> Result<Self> {
        self.check_source_run()?;
        self.verify_source_root_path_blocking()?;
        Ok(self.clone())
    }
    pub(crate) fn retry_source_run_blocking(&self) -> Result<Self> {
        if self.source.cancelled.load(Ordering::Acquire)
            || self.source.failed.load(Ordering::Acquire) != SourceState::RACE
        {
            return Err(RootedFsError::SourceRunTerminal);
        }
        self.verify_root_path_blocking()?;
        let mut next = self.clone();
        next.source = Arc::new(SourceState {
            selected_link: self.source.selected_link.clone(),
            session: AtomicBool::new(self.source.session.load(Ordering::Acquire)),
            ..Default::default()
        });
        Ok(next)
    }
    pub(crate) fn changed_source_read(&self, path: &RelativePath) -> RootedFsError {
        // A late admitted worker cannot revive an already terminal run.
        let _ = self.source.failed.compare_exchange(
            0,
            SourceState::RACE,
            Ordering::Release,
            Ordering::Relaxed,
        );
        RootedFsError::SourceBindingChanged(path.as_path().to_path_buf())
    }

    pub(super) fn check_source_run(&self) -> Result<()> {
        if self.source.cancelled.load(Ordering::Acquire)
            || self.source.failed.load(Ordering::Acquire) == SourceState::TERMINAL
        {
            return Err(RootedFsError::SourceRunTerminal);
        }
        if self.source.failed.load(Ordering::Acquire) == SourceState::ROOT_CHANGED {
            return Err(RootedFsError::RootChanged(self.root_path.as_ref().clone()));
        }
        if self.source.failed.load(Ordering::Acquire) == SourceState::RACE {
            return Err(RootedFsError::SourceRaceCutoff);
        }
        Ok(())
    }

    /// Resolve only the current operation. No descendant directory links are
    /// traversed. File links may use forward paths under the held root.
    fn with_source_follow_binding<T>(
        &self,
        path: &RelativePath,
        follow: bool,
        read: impl FnOnce(RawFd, &OsStr, &libc::stat) -> Result<T>,
    ) -> Result<T> {
        self.with_source_follow_binding_in(path, follow, None, read)
    }

    fn with_source_follow_binding_in<T>(
        &self,
        path: &RelativePath,
        follow: bool,
        pin: Option<&super::dir_pins::DirPin>,
        read: impl FnOnce(RawFd, &OsStr, &libc::stat) -> Result<T>,
    ) -> Result<T> {
        self.check_source_run()?;
        self.verify_source_root_path_blocking()?;
        // A top-level leaf already has a held parent. Borrow the root just
        // as we borrow a directory pin; a followed link can still replace it.
        let root_leaf =
            self.destination_namespace.is_none() && path.as_path().parent() == Some(Path::new(""));
        let (mut parent, mut name) = if pin.is_some() || root_leaf {
            let name = path
                .as_path()
                .file_name()
                .ok_or(RootedFsError::InvalidRelativePath)?;
            (None, name.to_owned())
        } else {
            let (fd, name) = self
                .open_parent_blocking(path.as_path())
                .map_err(|error| source_read_race(error, path.as_path()))?;
            (Some(fd), name)
        };
        let pinned_fd = pin.map_or(self.root_fd.as_raw_fd(), |pin| pin.raw());
        let mut parent_raw = parent.as_ref().map_or(pinned_fd, |fd| fd.as_raw_fd());
        let mut stat = stat_at_no_follow(parent_raw, &name)
            .map_err(|error| source_read_race(error, path.as_path()))?;
        if follow && stat.st_mode & libc::S_IFMT == libc::S_IFLNK {
            if let Some(selected) = self
                .source
                .selected_link
                .as_ref()
                .filter(|selected| path.as_path() == Path::new(&selected.name))
            {
                if NativeObservation::from_stat(&stat)? != selected.named
                    || target_at(parent_raw, &name)?.as_os_str().as_bytes()
                        != selected.target.as_os_str().as_bytes()
                {
                    return Err(self.changed_source_read(path));
                }
                parent = Some(selected.parent.try_clone()?);
                parent_raw = parent.as_ref().map_or(pinned_fd, |fd| fd.as_raw_fd());
                name = selected.leaf.clone();
                stat = stat_at_no_follow(parent_raw, &name)?;
                let selected_name = component_cstring(&selected.name)?;
                let mut current = MaybeUninit::<libc::stat>::zeroed();
                // SAFETY: held root, live selected name and writable stat. This
                // is an explicit operator-selected link, not descendant access.
                if unsafe {
                    libc::fstatat(
                        self.root_fd.as_raw_fd(),
                        selected_name.as_ptr(),
                        current.as_mut_ptr(),
                        0,
                    )
                } < 0
                {
                    return Err(self.changed_source_read(path));
                }
                // SAFETY: successful fstatat initialized the result.
                let current = unsafe { current.assume_init() };
                if NativeObservation::from_stat(&current)? != NativeObservation::from_stat(&stat)? {
                    return Err(self.changed_source_read(path));
                }
                if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
                    return Err(self.changed_source_read(path));
                }
            } else {
                let mut relative = path.as_path().to_path_buf();
                for hop in 0..40 {
                    let before = NativeObservation::from_stat(&stat)?;
                    let target = target_at(parent_raw, &name)?;
                    if NativeObservation::from_stat(&stat_at_no_follow(parent_raw, &name)?)?
                        != before
                    {
                        return Err(self.changed_source_read(path));
                    }
                    relative = self.confined_link_path(&relative, &target)?;
                    let (fd, target_name) = self
                        .open_follow_parent(&relative, path.as_path())
                        .map_err(|error| source_read_race(error, path.as_path()))?;
                    parent_raw = fd.as_raw_fd();
                    parent = Some(fd);
                    name = target_name;
                    stat = stat_at_no_follow(parent_raw, &name)
                        .map_err(|error| source_read_race(error, path.as_path()))?;
                    if stat.st_mode & libc::S_IFMT != libc::S_IFLNK {
                        break;
                    }
                    if hop == 39 {
                        return Err(RootedFsError::SourceFollowUnsupported(
                            path.as_path().to_path_buf(),
                        ));
                    }
                }
                if stat.st_mode & libc::S_IFMT == libc::S_IFDIR {
                    return Err(RootedFsError::SourceFollowDirectory(
                        path.as_path().to_path_buf(),
                    ));
                }
                if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
                    return Err(RootedFsError::SourceFollowUnsupported(
                        path.as_path().to_path_buf(),
                    ));
                }
            }
        }
        let parent_raw = parent.as_ref().map_or(pinned_fd, |fd| fd.as_raw_fd());
        let before = NativeObservation::from_stat(&stat)?;
        #[cfg(test)]
        self.pause_mutation(PublicationPausePoint::AfterSourceValidation);
        let value = read(parent_raw, &name, &stat)?;
        let after = NativeObservation::from_stat(
            &stat_at_no_follow(parent_raw, &name)
                .map_err(|error| source_read_race(error, path.as_path()))?,
        )?;
        if if stat.st_mode & libc::S_IFMT == libc::S_IFDIR {
            !before.same_binding(after)
        } else {
            before != after
        } {
            return Err(self.changed_source_read(path));
        }
        if let Some(pin) = pin {
            pin.verify(self)
                .map_err(|error| self.source_directory_pin_error(path, error))?;
        }
        self.verify_source_root_path_blocking()?;
        Ok(value)
    }

    fn confined_link_path(&self, source: &Path, target: &Path) -> Result<PathBuf> {
        let unsupported = || RootedFsError::SourceFollowUnsupported(source.to_path_buf());
        // These suffixes require a directory, but tree links may only follow
        // regular files. Path operations below can erase the suffix.
        let bytes = target.as_os_str().as_bytes();
        if bytes.ends_with(b"/") || bytes.ends_with(b"/.") || bytes == b"." {
            return Err(unsupported());
        }
        let (base, target) = if target.is_absolute() {
            // Absolute links are accepted only under the current held-root
            // address. Every remaining directory component opens no-follow.
            let root = std::fs::canonicalize(self.root_path())?;
            (
                Path::new(""),
                target
                    .strip_prefix(self.root_path())
                    .or_else(|_| target.strip_prefix(root))
                    .map_err(|_| unsupported())?,
            )
        } else {
            (source.parent().unwrap_or(Path::new("")), target)
        };
        if target.as_os_str().len() > crate::protocol::MAX_WIRE_PATH_BYTES {
            return Err(unsupported());
        }
        // Retain native dot/parent semantics. Parent traversal is admitted only
        // by the platform's confined lookup below, never lexical cancellation.
        let path = base.join(target);
        if path.as_os_str().len() > crate::protocol::MAX_WIRE_PATH_BYTES {
            return Err(unsupported());
        }
        Ok(path)
    }

    fn open_follow_parent(&self, path: &Path, logical: &Path) -> Result<(OwnedFd, OsString)> {
        if path.components().any(|part| part == Component::ParentDir) {
            let name = path
                .file_name()
                .ok_or_else(|| RootedFsError::SourceFollowUnsupported(logical.to_path_buf()))?;
            let parent = beneath::directory(
                self.root_fd.as_raw_fd(),
                path.parent().unwrap_or(Path::new(".")),
                logical,
            )?;
            Ok((parent, name.to_owned()))
        } else {
            let normalized: PathBuf = path
                .components()
                .filter_map(|component| match component {
                    Component::Normal(name) => Some(name),
                    _ => None,
                })
                .collect();
            self.open_parent_blocking(&normalized)
        }
    }

    fn with_source_input_binding<T>(
        &self,
        path: &RelativePath,
        read: impl FnOnce(RawFd, &OsStr, &libc::stat) -> Result<T>,
    ) -> Result<T> {
        self.with_source_follow_binding(path, true, read)
    }
    fn source_binding_from(parent_stat: &libc::stat, name: &OsStr) -> [u8; 32] {
        #[allow(clippy::unnecessary_cast)] // Native widths vary.
        let dev = parent_stat.st_dev as u64;
        #[allow(clippy::unnecessary_cast)]
        let ino = parent_stat.st_ino as u64;
        let mut named = blake3::Hasher::new();
        named.update(b"sy-entry-binding-v1\0");
        named.update(&dev.to_le_bytes());
        named.update(&ino.to_le_bytes());
        named.update(name.as_bytes());
        let named_binding = *named.finalize().as_bytes();
        let mut hash = blake3::Hasher::new();
        hash.update(&named_binding);
        hash.update(&dev.to_le_bytes());
        hash.update(&ino.to_le_bytes());
        hash.update(name.as_bytes());
        *hash.finalize().as_bytes()
    }

    pub(crate) fn source_input_binding_blocking(&self, path: &RelativePath) -> Result<[u8; 32]> {
        self.with_source_input_binding(path, |parent, name, _| {
            let parent_stat = stat_fd(parent)?;
            Ok(Self::source_binding_from(&parent_stat, name))
        })
        .map_err(|error| source_read_race(error, path.as_path()))
    }

    /// One rooted walk binding and identifying a regular SOURCE input
    /// without opening it. Observation-only candidates (including
    /// unreadable files) use this; data capture additionally opens.
    pub(crate) fn capture_source_observation_blocking(
        &self,
        path: &RelativePath,
        expected: crate::engine::domain::EntryIdentity,
        size: u64,
    ) -> Result<[u8; 32]> {
        self.with_source_input_binding(path, |parent, name, stat| {
            if stat.st_mode & libc::S_IFMT != libc::S_IFREG
                || crate::endpoint::source_identity::stat_identity(stat, EntryKind::File)
                    != Some(expected)
                || u64::try_from(stat.st_size).ok() != Some(size)
            {
                return Err(self.changed_source_read(path));
            }
            let parent_stat = stat_fd(parent)?;
            Ok(Self::source_binding_from(&parent_stat, name))
        })
    }

    /// One rooted walk binding, identifying, and opening a regular SOURCE
    /// input. The leaf stat, identity/size check, open, descriptor compare,
    /// and binding all observe the same held parent, replacing the separate
    /// binding/metadata/open walks whose interleavings needed revalidation.
    pub(crate) fn capture_source_input_blocking(
        &self,
        path: &RelativePath,
        expected: crate::engine::domain::EntryIdentity,
        size: u64,
    ) -> Result<(std::fs::File, [u8; 32])> {
        self.with_source_input_binding(path, |parent, name, stat| {
            if stat.st_mode & libc::S_IFMT != libc::S_IFREG
                || crate::endpoint::source_identity::stat_identity(stat, EntryKind::File)
                    != Some(expected)
                || u64::try_from(stat.st_size).ok() != Some(size)
            {
                return Err(self.changed_source_read(path));
            }
            let file = open_file_at(parent, name)
                .map_err(|error| source_read_race(error, path.as_path()))?;
            if NativeObservation::from_stat(stat)?
                != NativeObservation::from_stat(&stat_fd(file.as_raw_fd())?)?
            {
                return Err(self.changed_source_read(path));
            }
            #[cfg(test)]
            self.pause_mutation(PublicationPausePoint::AfterSourceBinding);
            let parent_stat = stat_fd(parent)?;
            let binding = Self::source_binding_from(&parent_stat, name);
            Ok((file, binding))
        })
    }
    pub(crate) fn source_input_identity_blocking(
        &self,
        path: &RelativePath,
    ) -> Result<Option<EntryIdentity>> {
        self.with_source_input_binding(path, |_, _, stat| {
            let kind = match stat.st_mode & libc::S_IFMT {
                libc::S_IFDIR => EntryKind::Directory,
                libc::S_IFLNK => EntryKind::Symlink,
                _ => EntryKind::File,
            };
            Ok(crate::endpoint::source_identity::stat_identity(stat, kind))
        })
    }
    pub(crate) fn source_scan_metadata_blocking(
        &self,
        path: &RelativePath,
        follow: bool,
    ) -> Result<crate::endpoint::FileMetadata> {
        self.with_source_follow_binding(path, follow, |_, _, stat| Self::metadata_from_stat(stat))
    }
    pub(crate) fn source_metadata_following_blocking(
        &self,
        path: &RelativePath,
    ) -> Result<crate::endpoint::FileMetadata> {
        self.source_scan_metadata_blocking(path, true)
    }
    pub(crate) fn validate_source_path_blocking(&self, path: &RelativePath) -> Result<()> {
        self.validate_source_binding_blocking(path.as_path())
    }
    pub(super) fn validate_source_binding_blocking(&self, path: &Path) -> Result<()> {
        self.verify_source_root_path_blocking()?;
        if !path.as_os_str().is_empty() {
            let (parent, name) = self.open_parent_blocking(path)?;
            stat_at_no_follow(parent.as_raw_fd(), &name)?;
        }
        Ok(())
    }
    pub(crate) fn check_source_removal_support_blocking(&self, path: &RelativePath) -> Result<()> {
        // This preflight checks the selected unlink address, not content
        // equality or eligibility. Preserved dangling links need no referent;
        // completion records decide which regular inputs can actually retire.
        self.with_source_follow_binding(path, false, |_, _, _| Ok(()))
    }
    pub(crate) fn direct_tree_stat_blocking(
        &self,
        parent: &File,
        name: &OsStr,
        path: &RelativePath,
    ) -> Result<libc::stat> {
        stat_at_no_follow(parent.as_raw_fd(), name)
            .map_err(|error| source_read_race(error, path.as_path()))
    }
    pub(crate) fn open_source_following_blocking(&self, path: &RelativePath) -> Result<File> {
        self.open_source_input_blocking(path)
    }
    pub(crate) fn open_source_input_blocking(&self, path: &RelativePath) -> Result<File> {
        self.with_source_input_binding(path, |parent, name, stat| {
            if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
                return Err(RootedFsError::SourceFollowUnsupported(
                    path.as_path().to_path_buf(),
                ));
            }
            let file = open_file_at(parent, name)
                .map_err(|error| source_read_race(error, path.as_path()))?;
            if NativeObservation::from_stat(stat)?
                != NativeObservation::from_stat(&stat_fd(file.as_raw_fd())?)?
            {
                return Err(self.changed_source_read(path));
            }
            #[cfg(test)]
            self.pause_mutation(PublicationPausePoint::AfterSourceBinding);
            Ok(file)
        })
    }
    pub(crate) fn validate_source_input_binding_blocking(&self, path: &RelativePath) -> Result<()> {
        self.with_source_input_binding(path, |_, _, _| Ok(()))
    }
    /// One rooted walk computing the binding and comparing the leaf
    /// observation against an already-open file descriptor.
    pub(crate) fn begin_source_input_binding_and_file_blocking(
        &self,
        path: &RelativePath,
        file: &std::fs::File,
    ) -> Result<[u8; 32]> {
        self.with_source_input_binding(path, |parent, name, stat| {
            if NativeObservation::from_stat(stat)?
                != NativeObservation::from_stat(&stat_fd(file.as_raw_fd())?)?
            {
                return Err(self.changed_source_read(path));
            }
            let parent_stat = stat_fd(parent)?;
            Ok(Self::source_binding_from(&parent_stat, name))
        })
    }

    /// One rooted walk comparing both the binding and the leaf observation
    /// against an already-open file descriptor.
    pub(crate) fn verify_source_input_binding_and_file_blocking(
        &self,
        path: &RelativePath,
        expected_binding: &[u8; 32],
        file: &std::fs::File,
    ) -> Result<()> {
        self.with_source_input_binding(path, |parent, name, stat| {
            if NativeObservation::from_stat(stat)?
                != NativeObservation::from_stat(&stat_fd(file.as_raw_fd())?)?
            {
                return Err(self.changed_source_read(path));
            }
            let parent_stat = stat_fd(parent)?;
            if &Self::source_binding_from(&parent_stat, name) != expected_binding {
                return Err(self.changed_source_read(path));
            }
            Ok(())
        })
    }

    pub(crate) fn validate_source_input_file_blocking(
        &self,
        path: &RelativePath,
        file: &File,
    ) -> Result<()> {
        self.with_source_input_binding(path, |_, _, stat| {
            if NativeObservation::from_stat(stat)?
                != NativeObservation::from_stat(&stat_fd(file.as_raw_fd())?)?
            {
                return Err(self.changed_source_read(path));
            }
            Ok(())
        })
    }
    pub(crate) fn source_input_removal_state_blocking(
        &self,
        path: &RelativePath,
    ) -> Result<(EntryIdentity, HardlinkSourceState)> {
        self.with_source_input_binding(path, |_, _, stat| {
            let version = crate::endpoint::local_identity::stat_identity(stat, EntryKind::File)
                .ok_or_else(|| self.changed_source_read(path))?;
            Ok((version, hardlink_state_from_stat(stat, path.as_path())?))
        })
    }
    pub(crate) fn source_entry_metadata_blocking(
        &self,
        path: &RelativePath,
        request: crate::engine::scan::ScanRequest,
    ) -> Result<crate::engine::domain::Entry> {
        self.with_source_follow_binding(path, request.follow_symlinks, |parent, name, stat| {
            Self::source_entry_from_scan_stat(parent, name, path, request, *stat)
        })
    }
    pub(crate) fn capture_source_file_metadata_blocking(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        size: u64,
        flags: bool,
    ) -> Result<(crate::endpoint::FileMetadata, Option<u32>)> {
        self.with_source_input_binding(path, |_, _, stat| {
            if stat.st_mode & libc::S_IFMT != libc::S_IFREG
                || crate::endpoint::source_identity::stat_identity(stat, EntryKind::File)
                    != Some(expected)
                || u64::try_from(stat.st_size).ok() != Some(size)
            {
                return Err(self.changed_source_read(path));
            }
            #[cfg(target_os = "macos")]
            let flags = flags.then_some(stat.st_flags);
            #[cfg(not(target_os = "macos"))]
            let flags = if flags {
                return Err(RootedFsError::UnsupportedPlatform);
            } else {
                None
            };
            Ok((Self::metadata_from_stat(stat)?, flags))
        })
    }

    /// Capture directory metadata without retaining a SOURCE input. Extended
    /// fields share one qualified FD and one strict current-version window;
    /// earlier descendant activity is not an immutable directory snapshot.
    pub(crate) fn capture_source_directory_metadata_blocking(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        request: super::DirectoryPreservationRequest,
    ) -> Result<(
        crate::endpoint::FileMetadata,
        super::DirectoryPreservation,
        Option<[u8; 32]>,
    )> {
        self.capture_source_directory_in(path, expected, request, None)
    }

    fn source_directory_pin_error(
        &self,
        path: &RelativePath,
        error: RootedFsError,
    ) -> RootedFsError {
        match source_read_race(error, path.as_path()) {
            RootedFsError::DestinationChanged(_) | RootedFsError::SourceBindingChanged(_) => {
                self.changed_source_read(path)
            }
            error => error,
        }
    }

    pub(crate) fn capture_source_directory_pinned_blocking(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        request: super::DirectoryPreservationRequest,
        pins: Option<&super::dir_pins::DirPinCache>,
    ) -> Result<(
        crate::endpoint::FileMetadata,
        super::DirectoryPreservation,
        Option<[u8; 32]>,
    )> {
        let Some(pins) = pins else {
            return self.capture_source_directory_in(path, expected, request, None);
        };
        let result = (|| {
            self.verify_source_root_path_blocking()?;
            let pin = pins
                .get(self, path, true)
                .map_err(|error| self.source_directory_pin_error(path, error))?;
            self.capture_source_directory_in(path, expected, request, pin.as_deref())
        })();
        if result.is_err() {
            pins.invalidate();
        }
        result
    }

    fn capture_source_directory_in(
        &self,
        path: &RelativePath,
        expected: EntryIdentity,
        request: super::DirectoryPreservationRequest,
        pin: Option<&super::dir_pins::DirPin>,
    ) -> Result<(
        crate::endpoint::FileMetadata,
        super::DirectoryPreservation,
        Option<[u8; 32]>,
    )> {
        let changed = || RootedFsError::SourceBindingChanged(path.as_path().to_path_buf());
        let (metadata, version, file, flags) =
            self.with_source_follow_binding_in(path, true, pin, |parent, name, stat| {
                if stat.st_mode & libc::S_IFMT != libc::S_IFDIR
                    || crate::endpoint::source_identity::stat_identity(stat, EntryKind::Directory)
                        != Some(expected)
                {
                    return Err(changed());
                }
                let mut metadata = Self::metadata_from_stat(stat)?;
                // Directory byte extent is not a transport input or a plan size.
                metadata.size = 0;
                #[cfg(target_os = "macos")]
                let flags = request.bsd_flags.then_some(stat.st_flags);
                #[cfg(not(target_os = "macos"))]
                let flags = if request.bsd_flags {
                    return Err(RootedFsError::UnsupportedPlatform);
                } else {
                    None
                };
                let version = NativeObservation::from_stat(stat)?;
                let inspect_acl =
                    cfg!(all(target_os = "macos", feature = "acl")) && request.acl_access;
                let file = if request.xattrs || request.acl || inspect_acl {
                    let file = File::from(
                        super::scan::open_dir_at(parent, name, path.as_path()).map_err(
                            |error| match error {
                                super::scan::RootedScanError::Metadata { source, .. } => {
                                    source_read_race(source.into(), path.as_path())
                                }
                                error => io::Error::other(error).into(),
                            },
                        )?,
                    );
                    let opened = stat_fd(file.as_raw_fd())?;
                    if NativeObservation::from_stat(&opened)? != version {
                        return Err(changed());
                    }
                    metadata = Self::metadata_from_stat(&opened)?;
                    metadata.size = 0;
                    Some(file)
                } else {
                    None
                };
                Ok((metadata, version, file, flags))
            })?;
        let Some(file) = file else {
            return Ok((
                metadata,
                super::DirectoryPreservation {
                    bsd_flags: flags,
                    ..Default::default()
                },
                None,
            ));
        };
        // Bracket this actual preservation read with the held handle's version;
        // discovery does not establish an immutable directory snapshot.
        let opening = stat_fd(file.as_raw_fd())?;
        let xattrs = request
            .xattrs
            .then(|| super::read_xattrs_from_file(&file))
            .transpose()?;
        let acl = request
            .acl
            .then(|| self.read_acl_from_file(&file))
            .transpose()?
            .map(|acl| acl.unwrap_or_default());
        // Failure to observe the ACL is not equality; the destination will
        // refuse an extended ACL that it cannot prove matches SOURCE.
        #[cfg(all(target_os = "macos", feature = "acl"))]
        let acl_access = request
            .acl_access
            .then(|| super::acl_macos::access_digest(file.as_raw_fd()).ok())
            .flatten();
        #[cfg(not(all(target_os = "macos", feature = "acl")))]
        let acl_access = None;
        if !staging::same_observation(&opening, &stat_fd(file.as_raw_fd())?) {
            return Err(changed());
        }
        self.with_source_follow_binding_in(path, true, pin, |_, _, stat| {
            if NativeObservation::from_stat(stat)? != version
                || NativeObservation::from_stat(&stat_fd(file.as_raw_fd())?)? != version
            {
                return Err(changed());
            }
            Ok(())
        })?;

        drop(file);
        Ok((
            metadata,
            super::DirectoryPreservation {
                xattrs,
                acl,
                bsd_flags: flags,
            },
            acl_access,
        ))
    }

    pub(crate) fn source_entry_from_scan_stat(
        parent: RawFd,
        name: &OsStr,
        path: &RelativePath,
        request: crate::engine::scan::ScanRequest,
        stat: libc::stat,
    ) -> Result<crate::engine::domain::Entry> {
        use super::scan::RootedScanError;
        super::scan::source_metadata_entry(parent, name, path, request, stat).map_err(|error| {
            match error {
                RootedScanError::EntryChanged(_) | RootedScanError::UnstableSymlink(_) => {
                    RootedFsError::SourceBindingChanged(path.as_path().to_path_buf())
                }
                RootedScanError::Metadata { source, .. }
                    if matches!(
                        source.raw_os_error(),
                        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                    ) =>
                {
                    RootedFsError::SourceBindingChanged(path.as_path().to_path_buf())
                }
                error => io::Error::other(error).into(),
            }
        })
    }
}
