//! Native spelling changes under one held destination parent.
use super::staging::{same_observation, same_preserved_state};
use super::{
    component_cstring, identity_from_stat, rename_noreplace_at, stat_at_optional, stat_fd, Result,
    RootedFsError, NEXT_TEMP_ID, TEMP_CREATE_ATTEMPTS,
};
use crate::engine::domain::EntryIdentity;
use crate::engine::namespace::RESPELL_RECOVERY_PREFIX;
use crate::fs_util::directory_stream::DirectoryStream;
use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

// Coupled with the reconciler's per-parent operation cap: do not admit
// a succession of full scans of an arbitrarily wide directory.
const MAX_PROOF_ENTRIES: usize = 4096;

/// Prove literal OLD and a native alias lookup of the same single-link regular
/// file. The caller qualifies the folding axis, mount and parent scope.
pub(crate) fn prove_native_spelling(
    parent: BorrowedFd<'_>,
    observed: &OsStr,
    desired: &OsStr,
    expected: EntryIdentity,
) -> Result<()> {
    let spelling = Spelling::open(parent, observed, desired, expected)?;
    let ([old, new], held) = spelling.observe([observed, desired])?;
    spelling.require_alias(old, new, &held, &spelling.before)
}

/// Repeat the proof, then change the literal spelling and return its new
/// identity. Acquire mutation admission after the read-only proof, then hold
/// it through both hops. A crash can leave OLD under a reserved sibling.
pub(crate) fn respell_native<T>(
    parent: BorrowedFd<'_>,
    observed: &OsStr,
    desired: &OsStr,
    expected: EntryIdentity,
    admit: impl FnOnce() -> Result<T>,
) -> Result<EntryIdentity> {
    Spelling::open(parent, observed, desired, expected)?.respell(rename_exclusive, admit)
}

struct Spelling<'a> {
    parent: BorrowedFd<'a>,
    observed: &'a OsStr,
    desired: &'a OsStr,
    file: OwnedFd,
    before: libc::stat,
}

#[derive(Default)]
struct Slot {
    literal: bool,
    named: Option<libc::stat>,
}

impl Slot {
    fn binds(&self, held: &libc::stat) -> bool {
        self.named
            .as_ref()
            .is_some_and(|named| same_observation(named, held))
    }

    fn vacant(&self) -> bool {
        !self.literal && self.named.is_none()
    }
}

impl<'a> Spelling<'a> {
    fn open(
        parent: BorrowedFd<'a>,
        observed: &'a OsStr,
        desired: &'a OsStr,
        expected: EntryIdentity,
    ) -> Result<Self> {
        for name in [observed, desired] {
            if matches!(name.as_bytes(), b"" | b"." | b"..") || name.as_bytes().contains(&b'/') {
                return Err(RootedFsError::InvalidRelativePath);
            }
            if name.as_bytes().contains(&0) {
                return Err(RootedFsError::PathContainsNul);
            }
        }
        if observed == desired {
            return Err(RootedFsError::InvalidRelativePath);
        }

        let fd = parent.as_raw_fd();
        let changed = || RootedFsError::DestinationChanged(observed.into());
        let named = stat_at_optional(fd, observed)?.ok_or_else(changed)?;
        if named.st_mode & libc::S_IFMT != libc::S_IFREG
            || named.st_nlink != 1
            || named.st_ino == 0
            || named.st_dev != stat_fd(fd)?.st_dev
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("native spelling requires a single-link regular file on its parent's mount: {observed:?}"),
            )
            .into());
        }
        if identity_from_stat(&named) != Some(expected) {
            return Err(changed());
        }

        let file = open_pin(fd, observed)?;
        let before = stat_fd(file.as_raw_fd())?;
        if !same_observation(&named, &before) {
            return Err(changed());
        }
        Ok(Self {
            parent,
            observed,
            desired,
            file,
            before,
        })
    }

    // Bracket readdir and the no-follow lookups with observations of the held
    // parent and object. A successful lookup alone does not prove literal bytes.
    fn observe<const N: usize>(&self, names: [&OsStr; N]) -> Result<([Slot; N], libc::stat)> {
        let fd = self.parent.as_raw_fd();
        let parent_before = stat_fd(fd)?;
        let before = stat_fd(self.file.as_raw_fd())?;
        if before.st_nlink != 1 || !same_preserved_state(&self.before, &before) {
            return Err(self.changed());
        }
        let mut slots = std::array::from_fn(|_| Slot::default());
        for (i, entry) in DirectoryStream::open(fd)?.enumerate() {
            if i >= MAX_PROOF_ENTRIES {
                return Err(io::Error::other(format!(
                    "parent exceeds {MAX_PROOF_ENTRIES} entries for native spelling proof: {:?}",
                    self.observed
                ))
                .into());
            }
            let entry = entry?;
            for (name, slot) in names.iter().zip(slots.iter_mut()) {
                slot.literal |= entry.as_os_str() == *name;
            }
        }
        for (name, slot) in names.into_iter().zip(slots.iter_mut()) {
            slot.named = stat_at_optional(fd, name)?;
        }
        let after = stat_fd(self.file.as_raw_fd())?;
        if !same_observation(&before, &after) || !same_observation(&parent_before, &stat_fd(fd)?) {
            return Err(self.changed());
        }
        Ok((slots, after))
    }

    fn require_alias(
        &self,
        old: Slot,
        new: Slot,
        held: &libc::stat,
        expected: &libc::stat,
    ) -> Result<()> {
        if old.literal
            && !new.literal
            && old.binds(held)
            && new.binds(held)
            && same_observation(expected, held)
        {
            Ok(())
        } else {
            Err(self.changed())
        }
    }

    fn respell<T>(
        self,
        mut rename: impl FnMut(RawFd, &OsStr, &OsStr) -> Result<()>,
        admit: impl FnOnce() -> Result<T>,
    ) -> Result<EntryIdentity> {
        let [old, new] = [self.observed, self.desired];
        let fd = self.parent.as_raw_fd();
        let ([observed, desired], held) = self.observe([old, new])?;
        self.require_alias(observed, desired, &held, &self.before)?;
        let _permit = admit()?;

        let direct = match rename(fd, old, new) {
            Ok(()) => true,
            Err(error) if occupied(&error) => false,
            Err(RootedFsError::Io(error)) if error.kind() == io::ErrorKind::Unsupported => {
                return Err(error.into());
            }
            Err(error) => return Err(self.uncertain(None, error)),
        };
        let ([observed, desired], held) = self
            .observe([old, new])
            .map_err(|error| self.uncertain(None, error))?;
        if direct
            && !observed.literal
            && desired.literal
            && desired.binds(&held)
            && observed.binds(&held)
        {
            return identity_from_stat(&held).ok_or_else(|| self.uncertain(None, self.changed()));
        }
        // An exclusive direct rename may reject even its own alias as occupied.
        // Proceed only if the native lookup and literal OLD still agree.
        let expected = if direct { &held } else { &self.before };
        self.require_alias(observed, desired, &held, expected)
            .map_err(|error| self.uncertain(None, error))?;

        for _ in 0..TEMP_CREATE_ATTEMPTS {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let stage = format!("{RESPELL_RECOVERY_PREFIX}{}-{id}", std::process::id());
            let stage = OsStr::new(&stage);
            let ([observed, desired, intermediate], current) = self.observe([old, new, stage])?;
            self.require_alias(observed, desired, &current, &held)?;
            if !intermediate.vacant() {
                continue;
            }
            match rename(fd, old, stage) {
                Ok(()) => {}
                Err(error) if occupied(&error) => continue,
                Err(error) => return Err(self.uncertain(Some(stage), error)),
            }
            return self.finish(stage, rename);
        }
        Err(RootedFsError::StagingNameExhausted(TEMP_CREATE_ATTEMPTS))
    }

    fn finish(
        &self,
        stage: &OsStr,
        mut rename: impl FnMut(RawFd, &OsStr, &OsStr) -> Result<()>,
    ) -> Result<EntryIdentity> {
        let names = [self.observed, self.desired, stage];
        let fd = self.parent.as_raw_fd();
        let ([old, new, intermediate], custody) = self
            .observe(names)
            .map_err(|error| self.uncertain(Some(stage), error))?;
        if !intermediate.literal || !intermediate.binds(&custody) {
            return Err(self.uncertain(Some(stage), self.changed()));
        }
        let cause = if old.vacant() && new.vacant() {
            let renamed = rename(fd, stage, self.desired);
            let ([old, new, intermediate], held) = self
                .observe(names)
                .map_err(|error| self.uncertain(Some(stage), error))?;
            if renamed.is_ok()
                && !old.literal
                && old.binds(&held)
                && new.literal
                && new.binds(&held)
                && intermediate.vacant()
            {
                return identity_from_stat(&held)
                    .ok_or_else(|| self.uncertain(Some(stage), self.changed()));
            }
            let cause = renamed.err().unwrap_or_else(|| self.changed());
            if !old.vacant()
                || !intermediate.literal
                || !intermediate.binds(&held)
                || !same_observation(&custody, &held)
            {
                return Err(self.uncertain(Some(stage), cause));
            }
            cause
        } else {
            if !old.vacant() {
                return Err(self.uncertain(Some(stage), self.changed()));
            }
            self.changed()
        };

        rename(fd, stage, self.observed).map_err(|error| {
            self.uncertain(
                Some(stage),
                format_args!("{cause}; restoring OLD failed: {error}"),
            )
        })?;
        let ([old, temporary], held) = self
            .observe([self.observed, stage])
            .map_err(|error| self.uncertain(Some(stage), error))?;
        if !old.literal || !old.binds(&held) || !temporary.vacant() {
            return Err(self.uncertain(
                Some(stage),
                format_args!("{cause}; could not verify restored OLD"),
            ));
        }
        Err(io::Error::other(format!(
            "native respelling {:?} to {:?} failed, original spelling restored: {cause}",
            self.observed, self.desired,
        ))
        .into())
    }

    fn changed(&self) -> RootedFsError {
        RootedFsError::DestinationChanged(self.observed.into())
    }

    fn uncertain(&self, stage: Option<&OsStr>, cause: impl std::fmt::Display) -> RootedFsError {
        RootedFsError::NamespaceMutationUncertain {
            operation: "native respelling",
            path: PathBuf::from(stage.unwrap_or(self.observed)),
            source: io::Error::other(format!(
                "OLD {:?}, desired {:?}, recovery sibling {stage:?}: {cause}",
                self.observed, self.desired,
            )),
        }
    }
}

fn occupied(error: &RootedFsError) -> bool {
    matches!(error, RootedFsError::Io(error) if error.kind() == io::ErrorKind::AlreadyExists)
}

fn rename_exclusive(parent: RawFd, source: &OsStr, destination: &OsStr) -> Result<()> {
    if rename_noreplace_at(parent, source, parent, destination)? {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "native no-replace rename unavailable",
        )
        .into())
    }
}

fn open_pin(parent: RawFd, name: &OsStr) -> Result<OwnedFd> {
    let name = component_cstring(name)?;
    #[cfg(target_os = "linux")]
    let flags = libc::O_PATH;
    #[cfg(target_os = "macos")]
    let flags = libc::O_EVTONLY;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let flags = libc::O_RDONLY | libc::O_NONBLOCK;
    // SAFETY: parent remains held and name is a live single component. No
    // leaf symlink is followed, and the descriptor is verified before use.
    let fd = unsafe {
        libc::openat(
            parent,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: successful openat returned a fresh descriptor owned by this call.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::os::fd::AsFd;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    fn fixture(name: &OsStr) -> (tempfile::TempDir, File, EntryIdentity) {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(name), b"original").unwrap();
        let parent = File::open(root.path()).unwrap();
        let stat = stat_at_optional(parent.as_raw_fd(), name).unwrap().unwrap();
        (root, parent, identity_from_stat(&stat).unwrap())
    }

    fn literal_names(root: &Path) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn proof_rejects_distinct_entries_hardlinks_stale_identity_and_path_components() {
        let (old, new) = (OsStr::new("one"), OsStr::new("two"));
        let (root, parent, expected) = fixture(old);
        assert!(prove_native_spelling(parent.as_fd(), old, new, expected).is_err());
        for invalid in ["", ".", "..", "/one", "one/two", "one\0two"] {
            assert!(
                prove_native_spelling(parent.as_fd(), OsStr::new(invalid), new, expected).is_err()
            );
        }

        fs::write(root.path().join(new), b"foreign").unwrap();
        assert!(prove_native_spelling(parent.as_fd(), old, new, expected).is_err());
        fs::remove_file(root.path().join(new)).unwrap();
        fs::hard_link(root.path().join(old), root.path().join(new)).unwrap();
        let stat = stat_at_optional(parent.as_raw_fd(), old).unwrap().unwrap();
        let shared = identity_from_stat(&stat).unwrap();
        assert!(respell_native(parent.as_fd(), old, new, shared, || Ok(())).is_err());
        assert_eq!(literal_names(root.path()), [old.to_owned(), new.to_owned()]);

        fs::remove_file(root.path().join(new)).unwrap();
        fs::write(root.path().join(old), b"changed object version").unwrap();
        assert!(matches!(
            Spelling::open(parent.as_fd(), old, new, expected),
            Err(RootedFsError::DestinationChanged(_))
        ));
        symlink(old, root.path().join(new)).unwrap();
        let stat = stat_at_optional(parent.as_raw_fd(), new).unwrap().unwrap();
        let link = identity_from_stat(&stat).unwrap();
        assert!(prove_native_spelling(parent.as_fd(), new, old, link).is_err());
    }

    #[test]
    fn native_alias_and_forced_direct_noop_publish_exact_bytes_where_supported() {
        for (old, new, force_noop) in [
            ("CamelCase", "camelcase", false),
            ("CamelCase", "camelcase", true),
            ("caf\u{e9}", "cafe\u{301}", false),
            ("cafe\u{301}", "caf\u{e9}", false),
        ] {
            let (old, new) = (OsStr::new(old), OsStr::new(new));
            let (root, parent, expected) = fixture(old);
            if literal_names(root.path()) != [old.to_owned()]
                || fs::symlink_metadata(root.path().join(new)).is_err()
            {
                continue;
            }
            prove_native_spelling(parent.as_fd(), old, new, expected).unwrap();
            assert!(prove_native_spelling(parent.as_fd(), new, old, expected).is_err());
            assert_eq!(literal_names(root.path()), [old.to_owned()]);
            let before = stat_at_optional(parent.as_raw_fd(), old).unwrap().unwrap();
            let result = if force_noop {
                let mut hops = 0;
                let result = Spelling::open(parent.as_fd(), old, new, expected)
                    .unwrap()
                    .respell(
                        |fd, from, to| {
                            hops += 1;
                            if hops == 1 {
                                return Ok(());
                            }
                            rename_exclusive(fd, from, to)
                        },
                        || Ok(()),
                    );
                assert_eq!(hops, 3);
                result
            } else {
                respell_native(parent.as_fd(), old, new, expected, || Ok(()))
            };
            let published = result.unwrap();
            let after = stat_at_optional(parent.as_raw_fd(), new).unwrap().unwrap();
            assert_eq!(published, identity_from_stat(&after).unwrap());
            assert!(same_preserved_state(&before, &after));
            assert_eq!(literal_names(root.path()), [new.to_owned()]);
            assert_eq!(fs::read(root.path().join(new)).unwrap(), b"original");
        }
    }

    #[test]
    fn failed_second_hop_restores_only_from_custody_into_vacant_old() {
        for occupied_old in [false, true] {
            let (old, new, stage) = (
                OsStr::new("one"),
                OsStr::new("two"),
                OsStr::new(".sy-respell-test"),
            );
            let (root, parent, expected) = fixture(old);
            let spelling = Spelling::open(parent.as_fd(), old, new, expected).unwrap();
            rename_exclusive(parent.as_raw_fd(), old, stage).unwrap();
            let error = spelling
                .finish(stage, |fd, from, to| {
                    if to == new {
                        if occupied_old {
                            fs::write(root.path().join(old), b"foreign").unwrap();
                        }
                        return Err(io::Error::from_raw_os_error(libc::EACCES).into());
                    }
                    rename_exclusive(fd, from, to)
                })
                .unwrap_err();
            if occupied_old {
                assert!(matches!(
                    error,
                    RootedFsError::NamespaceMutationUncertain { .. }
                ));
                assert!(error.to_string().contains(".sy-respell-test"));
                assert_eq!(fs::read(root.path().join(stage)).unwrap(), b"original");
                assert_eq!(fs::read(root.path().join(old)).unwrap(), b"foreign");
            } else {
                assert!(error.to_string().contains("original spelling restored"));
                assert_eq!(fs::read(root.path().join(old)).unwrap(), b"original");
                assert_eq!(literal_names(root.path()), [old.to_owned()]);
            }
        }
    }

    #[test]
    fn failed_second_hop_does_not_restore_a_substituted_intermediate() {
        let (old, new, stage, moved) = (
            OsStr::new("one"),
            OsStr::new("two"),
            OsStr::new(".sy-respell-test"),
            OsStr::new("moved"),
        );
        let (root, parent, expected) = fixture(old);
        let spelling = Spelling::open(parent.as_fd(), old, new, expected).unwrap();
        rename_exclusive(parent.as_raw_fd(), old, stage).unwrap();
        let error = spelling
            .finish(stage, |fd, from, to| {
                assert_eq!(to, new);
                rename_exclusive(fd, from, moved)?;
                fs::write(root.path().join(stage), b"foreign").unwrap();
                Err(io::Error::from_raw_os_error(libc::EACCES).into())
            })
            .unwrap_err();
        assert!(matches!(
            error,
            RootedFsError::NamespaceMutationUncertain { .. }
        ));
        assert!(stat_at_optional(parent.as_raw_fd(), old).unwrap().is_none());
        assert_eq!(fs::read(root.path().join(stage)).unwrap(), b"foreign");
        assert_eq!(fs::read(root.path().join(moved)).unwrap(), b"original");
    }
}
