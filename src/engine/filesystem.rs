use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Filesystem {
    #[default]
    Other,
    #[cfg(target_os = "macos")]
    Apfs,
    #[cfg(unix)]
    Exfat,
    #[cfg(unix)]
    Fat,
    #[cfg(unix)]
    Hfs,
}

impl Filesystem {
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
        #[cfg(unix)]
        {
            matches!(self, Self::Fat | Self::Exfat)
        }
        #[cfg(windows)]
        {
            false
        }
    }

    // Compare against the exact stored tick, not a symmetric tolerance:
    // adjacent ticks can represent different versions only a nanosecond apart.
    pub(super) fn stores(self, source: &Observed, dest: &Observed) -> bool {
        let (sec, ns) = (source.modified_seconds, source.modified_nanoseconds);
        let stored = match self {
            #[cfg(unix)]
            Self::Exfat => (sec, ns / 10_000_000 * 10_000_000),
            #[cfg(unix)]
            Self::Fat => (sec & !1, 0),
            #[cfg(unix)]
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
    let check = |candidate: &OsStr, managed: bool| match inspect_at(dir, candidate) {
        Ok(mut entry) => {
            entry.name = candidate.to_owned();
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
    let Ok(mut file) = open_for_inspection(dir, &entry.name) else {
        return false;
    };
    let mut header = [0; 24];
    file.read_exact(&mut header).is_ok()
        && &header == b"\0\x05\x16\x07\0\x02\0\0Mac OS X        "
        && inspect_at(dir, OsStr::from_bytes(base)).is_ok()
}
