use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Filesystem {
    #[default]
    Other,
    #[cfg(target_os = "macos")]
    Apfs,
    Exfat,
    Fat,
    Hfs,
}

impl Filesystem {
    pub(super) fn detect(dir: &File) -> Self {
        let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: dir remains open and fstatfs initializes stat on success.
        let stat = unsafe {
            if libc::fstatfs(dir.as_raw_fd(), stat.as_mut_ptr()) != 0 {
                return Self::Other;
            }
            stat.assume_init()
        };
        #[cfg(target_os = "macos")]
        match stat.f_fstypename.map(|c| c as u8) {
            [b'e', b'x', b'f', b'a', b't', 0, ..] => Self::Exfat,
            [b'm', b's', b'd', b'o', b's', 0, ..] => Self::Fat,
            [b'h', b'f', b's', 0, ..] => Self::Hfs,
            [b'a', b'p', b'f', b's', 0, ..] => Self::Apfs,
            _ => Self::Other,
        }
        #[cfg(target_os = "linux")]
        match stat.f_type as u32 {
            0x2011_bab0 => Self::Exfat,
            0x4d44 => Self::Fat,
            0x4244 | 0x482b => Self::Hfs,
            _ => Self::Other,
        }
    }

    pub(super) fn name_order(self, dir: &File) -> NameOrder {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: fpathconf borrows the live directory descriptor.
            let ignore_case =
                unsafe { libc::fpathconf(dir.as_raw_fd(), libc::_PC_CASE_SENSITIVE) == 0 };
            if matches!(self, Self::Apfs | Self::Hfs) {
                NameOrder::Canonical { ignore_case }
            } else if ignore_case {
                NameOrder::CaseInsensitive
            } else {
                NameOrder::Raw
            }
        }
        #[cfg(target_os = "linux")]
        {
            let _ = dir;
            if self.fat_family() {
                NameOrder::CaseInsensitive
            } else {
                NameOrder::Raw
            }
        }
    }

    pub(super) fn needs_rename(self, source: &OsStr, dest: &OsStr) -> bool {
        if source == dest {
            return false;
        }
        // HFS+ always decomposes the stored spelling. A normalization-only
        // rename there would report an update forever.
        #[cfg(target_os = "macos")]
        if self == Self::Hfs {
            return !NameOrder::Canonical { ignore_case: false }
                .compare(source, dest)
                .is_eq();
        }
        true
    }

    pub(super) fn fat_family(self) -> bool {
        matches!(self, Self::Fat | Self::Exfat)
    }

    // Compare against the exact stored tick, not a symmetric tolerance:
    // adjacent ticks can represent different versions only a nanosecond apart.
    pub(super) fn stores(self, source: &Observed, dest: &Observed) -> bool {
        let (sec, ns) = (source.modified_seconds, source.modified_nanoseconds);
        let stored = match self {
            Self::Exfat => (sec, ns / 10_000_000 * 10_000_000),
            Self::Fat => (sec & !1, 0),
            Self::Hfs => (sec, 0),
            _ => (sec, ns),
        };
        stored == (dest.modified_seconds, dest.modified_nanoseconds)
    }
}

// A rename or unlink on FAT can also replace or remove ._name, even
// without -X. Never let the OS do that to an unrelated user file.
#[cfg(target_os = "macos")]
pub(super) fn protect_sidecar(dir: &File, name: &OsStr, rel: &Path) -> Result<(), SyncError> {
    let check =
        |candidate: &OsStr, managed: bool| match stat_no_follow(dir, &c_string(candidate, rel)?) {
            Ok(stat) => {
                let entry = observed_from_stat(candidate.to_owned(), &stat);
                if apple_double(dir, &entry) != managed {
                    return Err(SyncError::at(
                        rel,
                        format!("AppleDouble name conflict: {candidate:?}"),
                    ));
                }
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(sync_io_error(rel, "cannot check AppleDouble name", &e)),
        };
    if name.as_bytes().starts_with(b"._") {
        check(name, false)?;
    }
    let mut sidecar = OsString::from("._");
    sidecar.push(name);
    check(&sidecar, true)
}

// macOS manages paired AppleDouble files itself on FAT volumes. Never
// classify a user file by its prefix alone, or open a symlink to inspect it.
#[cfg(target_os = "macos")]
pub(super) fn apple_double(dir: &File, entry: &Observed) -> bool {
    let Some(base) = entry.name.as_bytes().strip_prefix(b"._") else {
        return false;
    };
    if entry.kind != Kind::File || matches!(base, b"" | b"." | b"..") || entry.size < 26 {
        return false;
    }
    let Ok(mut file) = open_at(
        dir,
        &entry.name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    ) else {
        return false;
    };
    let mut header = [0; 24];
    file.read_exact(&mut header).is_ok()
        && &header == b"\0\x05\x16\x07\0\x02\0\0Mac OS X        "
        && stat_at(dir, OsStr::from_bytes(base), Path::new(&entry.name)).is_ok()
}
