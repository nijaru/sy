use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Filesystem {
    #[default]
    Other,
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

    pub(super) fn ignores_case(self, dir: &File) -> bool {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: fpathconf borrows the live directory descriptor.
            unsafe { libc::fpathconf(dir.as_raw_fd(), libc::_PC_CASE_SENSITIVE) == 0 }
        }
        #[cfg(target_os = "linux")]
        {
            let _ = dir;
            self.fat_family()
        }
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
            Self::Other => (sec, ns),
        };
        stored == (dest.modified_seconds, dest.modified_nanoseconds)
    }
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
