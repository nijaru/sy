//! Unix filesystem operations. Child names are single components relative to
//! an open parent; opens and observations never follow the final symlink.
use super::*;
use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::fs::MetadataExt;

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
}

impl Observed {
    pub(super) fn from_metadata(name: OsString, meta: &fs::Metadata) -> Self {
        let file_type = meta.file_type();
        let kind = if file_type.is_dir() {
            Kind::Directory
        } else if file_type.is_file() {
            Kind::File
        } else if file_type.is_symlink() {
            Kind::Symlink
        } else {
            Kind::Special
        };
        let (seconds, nanos) = meta.modified().map(time_parts).unwrap_or((0, 0));
        Self {
            name,
            kind,
            size: meta.len(),
            modified_seconds: seconds,
            modified_nanoseconds: nanos,
            mode: meta.mode(),
            nlink: meta.nlink(),
            xattrs: Vec::new(),
            identity: Some(metadata_identity(meta)),
        }
    }
}

pub(super) fn permission_bits(meta: &fs::Metadata) -> u32 {
    meta.mode() & 0o7777
}

pub(super) fn file_identity(_: &File, meta: &fs::Metadata) -> io::Result<FileIdentity> {
    Ok(metadata_identity(meta))
}

pub(super) use open_read_at as open_metadata_at;

pub fn metadata_identity(meta: &fs::Metadata) -> FileIdentity {
    FileIdentity(meta.dev(), meta.ino())
}

fn c_string(name: &OsStr, rel: &Path) -> Result<CString, SyncError> {
    CString::new(name.as_bytes())
        .map_err(|_| SyncError::at(rel, "path component contains a NUL byte"))
}

pub(super) fn open_root_fd(root: &Path) -> io::Result<File> {
    let c = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

fn open_at(dir: &File, name: &OsStr, flags: libc::c_int) -> io::Result<File> {
    let c = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name contains NUL"))?;
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), flags) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

pub(super) fn open_directory_at(dir: &File, name: &OsStr) -> io::Result<File> {
    open_at(
        dir,
        name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
    )
}

pub(super) fn open_read_at(dir: &File, name: &OsStr) -> io::Result<File> {
    open_at(
        dir,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
    )
}

// Callers must check the resulting file type before reading.
pub(super) fn open_for_inspection(dir: &File, name: &OsStr) -> io::Result<File> {
    open_at(
        dir,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    )
}

pub(super) fn inspect_at(dir: &File, name: &OsStr) -> io::Result<Observed> {
    let stat = stat_no_follow(dir, &c_string_io(name)?)?;
    Ok(observed_from_stat(OsString::new(), &stat))
}

fn stat_at_cstr(dir: &File, name: &CStr, rel: &Path) -> Result<libc::stat, SyncError> {
    stat_no_follow(dir, name)
        .map_err(|error| sync_io_error(rel, "cannot inspect source entry", &error))
}

fn stat_no_follow(dir: &File, name: &CStr) -> io::Result<libc::stat> {
    // SAFETY: the directory and NUL-terminated name stay live for fstatat.
    // stat is only returned after the kernel has initialized it.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stat)
}

/// `st_dev` is `i32` on macOS and `u64` on Linux; the cast is
/// load-bearing on one platform and linted as unnecessary on the other.
#[allow(clippy::unnecessary_cast)]
fn stat_dev_key(stat: &libc::stat) -> u64 {
    stat.st_dev as u64
}

// `st_mode`/`st_nlink` widths differ per platform; `From`
// conversions are load-bearing on macOS and linted as useless
// on Linux.
#[allow(clippy::useless_conversion)]
fn observed_from_stat(name: OsString, stat: &libc::stat) -> Observed {
    let mode = u32::from(stat.st_mode);
    let kind = match mode & u32::from(libc::S_IFMT) {
        x if x == u32::from(libc::S_IFDIR) => Kind::Directory,
        x if x == u32::from(libc::S_IFREG) => Kind::File,
        x if x == u32::from(libc::S_IFLNK) => Kind::Symlink,
        _ => Kind::Special,
    };
    let (seconds, nanos) = (stat.st_mtime, stat.st_mtime_nsec as u32);
    let identity = FileIdentity(stat_dev_key(stat), stat.st_ino);
    Observed {
        name,
        kind,
        size: if stat.st_size < 0 {
            0
        } else {
            stat.st_size as u64
        },
        modified_seconds: seconds,
        modified_nanoseconds: nanos,
        mode,
        nlink: u64::from(stat.st_nlink),
        xattrs: Vec::new(),
        identity: Some(identity),
    }
}

#[cfg(target_os = "macos")]
fn raw_flistxattr(fd: libc::c_int, buf: *mut libc::c_char, size: libc::size_t) -> libc::ssize_t {
    unsafe { libc::flistxattr(fd, buf, size, 0) }
}
#[cfg(not(target_os = "macos"))]
fn raw_flistxattr(fd: libc::c_int, buf: *mut libc::c_char, size: libc::size_t) -> libc::ssize_t {
    unsafe { libc::flistxattr(fd, buf, size) }
}
#[cfg(target_os = "macos")]
fn raw_fgetxattr(
    fd: libc::c_int,
    name: *const libc::c_char,
    buf: *mut libc::c_void,
    size: libc::size_t,
) -> libc::ssize_t {
    unsafe { libc::fgetxattr(fd, name, buf, size, 0, 0) }
}
#[cfg(not(target_os = "macos"))]
fn raw_fgetxattr(
    fd: libc::c_int,
    name: *const libc::c_char,
    buf: *mut libc::c_void,
    size: libc::size_t,
) -> libc::ssize_t {
    unsafe { libc::fgetxattr(fd, name, buf, size) }
}

#[cfg(target_os = "macos")]
const XATTR_NO_ATTR: libc::c_int = libc::ENOATTR;
#[cfg(not(target_os = "macos"))]
const XATTR_NO_ATTR: libc::c_int = libc::ENODATA;

fn is_acl_xattr(name: &OsStr) -> bool {
    ACL_XATTR_NAMES
        .iter()
        .any(|acl| name.as_bytes() == acl.as_bytes())
}

fn list_xattrs_fd(file: &File, rel: &Path) -> Result<Vec<OsString>, SyncError> {
    for _ in 0..4 {
        let size = raw_flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0);
        if size < 0 {
            return Err(sync_io_error(
                rel,
                "cannot list extended attributes",
                &io::Error::last_os_error(),
            ));
        }
        if size == 0 {
            return Ok(Vec::new());
        }
        let mut buffer = vec![0u8; size as usize];
        let written = raw_flistxattr(
            file.as_raw_fd(),
            buffer.as_mut_ptr() as *mut libc::c_char,
            buffer.len(),
        );
        if written < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ERANGE) {
                continue;
            }
            return Err(sync_io_error(
                rel,
                "cannot list extended attributes",
                &error,
            ));
        }
        buffer.truncate(written as usize);
        let mut names = Vec::new();
        for name in buffer.split(|byte| *byte == 0) {
            // macOS maintains this process-provenance marker itself. It isn't
            // portable metadata and must not be overwritten on the receiver.
            if !name.is_empty() && !(cfg!(target_os = "macos") && name == b"com.apple.provenance") {
                names.push(OsString::from_vec(name.to_vec()));
            }
        }
        return Ok(names);
    }
    Err(SyncError::at(
        rel,
        "extended attribute list changed while reading",
    ))
}

fn get_xattr_fd(file: &File, name: &OsStr, rel: &Path) -> Result<Option<Vec<u8>>, SyncError> {
    let c = c_string(name, rel)?;
    for _ in 0..4 {
        let size = raw_fgetxattr(file.as_raw_fd(), c.as_ptr(), std::ptr::null_mut(), 0);
        if size < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(XATTR_NO_ATTR) {
                return Ok(None);
            }
            return Err(sync_io_error(rel, "cannot read extended attribute", &error));
        }
        let mut buffer = vec![0u8; size as usize];
        let written = raw_fgetxattr(
            file.as_raw_fd(),
            c.as_ptr(),
            buffer.as_mut_ptr() as *mut libc::c_void,
            buffer.len(),
        );
        if written < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(XATTR_NO_ATTR) {
                return Ok(None);
            }
            if error.raw_os_error() == Some(libc::ERANGE) {
                continue;
            }
            return Err(sync_io_error(rel, "cannot read extended attribute", &error));
        }
        buffer.truncate(written as usize);
        return Ok(Some(buffer));
    }
    Err(SyncError::at(
        rel,
        "extended attribute changed while reading",
    ))
}

pub(super) fn read_xattrs_and_acls_fd(
    file: &File,
    preserve_xattrs: bool,
    preserve_acls: bool,
    rel: &Path,
) -> Result<Vec<(OsString, Vec<u8>)>, SyncError> {
    let mut out = Vec::new();
    if preserve_xattrs {
        for name in list_xattrs_fd(file, rel)? {
            if is_acl_xattr(&name) {
                continue;
            }
            if let Some(value) = get_xattr_fd(file, &name, rel)? {
                out.push((name, value));
            }
        }
    }
    if preserve_acls {
        for name in ACL_XATTR_NAMES {
            let name = OsString::from(name);
            if let Some(value) = get_xattr_fd(file, &name, rel)? {
                out.push((name, value));
            }
        }
    }
    out.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));
    Ok(out)
}

#[cfg(target_os = "macos")]
pub(super) fn open_symlink(dir: &File, name: &OsStr, rel: &Path) -> Result<File, SyncError> {
    // O_SYMLINK opens the link itself; adding O_NOFOLLOW would reject it.
    let link = open_at(
        dir,
        name,
        libc::O_SYMLINK | libc::O_CLOEXEC | libc::O_NONBLOCK,
    )
    .map_err(|e| sync_io_error(rel, "cannot open symlink", &e))?;
    if !link.metadata().is_ok_and(|m| m.is_symlink()) {
        return Err(SyncError::at(rel, "symlink changed during sync"));
    }
    Ok(link)
}

#[cfg(target_os = "macos")]
pub(super) fn read_link_attrs(
    dir: &File,
    entry: &mut Observed,
    rel: &Path,
) -> Result<(), SyncError> {
    if entry.kind == Kind::Symlink {
        let link = open_symlink(dir, &entry.name, rel)?;
        entry.xattrs = read_xattrs_and_acls_fd(&link, true, false, rel)?;
    }
    Ok(())
}

fn clear_errno() {
    #[cfg(target_os = "macos")]
    unsafe {
        *libc::__error() = 0;
    }
    #[cfg(not(target_os = "macos"))]
    unsafe {
        *libc::__errno_location() = 0;
    }
}

struct DirStream(*mut libc::DIR);

impl Drop for DirStream {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                libc::closedir(self.0);
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

pub(super) fn read_dir_fd(
    dir: &File,
    rel: &Path,
    preserve_xattrs: bool,
    preserve_acls: bool,
    cancelled: &AtomicBool,
) -> Result<Listing, SyncError> {
    let owned = dir
        .try_clone()
        .map_err(|error| sync_io_error(rel, "cannot list directory", &error))?;
    let raw_fd = owned.into_raw_fd();
    let stream_ptr = unsafe { libc::fdopendir(raw_fd) };
    if stream_ptr.is_null() {
        drop(unsafe { File::from_raw_fd(raw_fd) });
        return Err(sync_io_error(
            rel,
            "cannot list directory",
            &io::Error::last_os_error(),
        ));
    }
    let stream = DirStream(stream_ptr);
    let mut entries = Sorter::default();
    #[cfg(target_os = "macos")]
    let mut fat = None;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(SyncError::at(rel, "cancelled"));
        }
        clear_errno();
        let entry = unsafe { libc::readdir(stream.0) };
        if entry.is_null() {
            let error = io::Error::last_os_error();
            if error.raw_os_error().unwrap_or(0) != 0 {
                return Err(sync_io_error(rel, "cannot read directory entry", &error));
            }
            break;
        }
        // readdir owns the NUL-terminated name until the next call on this
        // stream. Use it directly for fstatat; only the listing needs a copy.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let stat = stat_at_cstr(dir, name, rel)?;
        let mut observed = observed_from_stat(OsStr::from_bytes(name.to_bytes()).to_owned(), &stat);
        #[cfg(target_os = "macos")]
        if name.to_bytes().starts_with(b"._")
            && *fat.get_or_insert_with(|| Filesystem::detect(dir).fat_family())
        {
            if !filesystem::apple_double(dir, &observed) {
                // A literal ._ file is still user data, but macOS reserves
                // these names and rejects even listing their xattrs.
                entries.push(observed, cancelled)?;
            }
            continue;
        }
        if (preserve_xattrs || preserve_acls)
            && matches!(observed.kind, Kind::File | Kind::Directory)
        {
            match open_at(
                dir,
                &observed.name,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            ) {
                Ok(child) => {
                    observed.xattrs =
                        read_xattrs_and_acls_fd(&child, preserve_xattrs, preserve_acls, rel)?;
                }
                // An unreadable sibling (often excluded, or merely
                // sharing a directory with a single-file operand)
                // must not abort listing; a selected entry fails
                // again at open/copy time where it belongs.
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
                Err(error) => {
                    return Err(sync_io_error(rel, "cannot open source entry", &error));
                }
            }
        }
        #[cfg(target_os = "macos")]
        if preserve_xattrs {
            read_link_attrs(dir, &mut observed, rel)?;
        }
        entries.push(observed, cancelled)?;
    }
    drop(stream);
    entries.finish(cancelled)
}

pub(super) fn observe_dir_fd(
    dir: &File,
    rel: &Path,
    preserve_xattrs: bool,
    preserve_acls: bool,
) -> Result<Observed, SyncError> {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(dir.as_raw_fd(), &mut stat) };
    if rc != 0 {
        return Err(sync_io_error(
            rel,
            "cannot inspect source directory",
            &io::Error::last_os_error(),
        ));
    }
    let mut observed = observed_from_stat(OsString::new(), &stat);
    if observed.kind != Kind::Directory {
        return Err(SyncError::at(rel, "source entry is not a directory"));
    }
    if preserve_xattrs || preserve_acls {
        observed.xattrs = read_xattrs_and_acls_fd(dir, preserve_xattrs, preserve_acls, rel)?;
    }
    Ok(observed)
}

pub(super) fn observe_entry_fd(
    root: &File,
    rel: &Path,
    preserve_xattrs: bool,
    preserve_acls: bool,
) -> Result<Option<Observed>, SyncError> {
    validate_rel(rel)?;
    let (parent, name) = open_rel_parent_and_name(root, rel)?;
    let stat = match stat_no_follow(&parent, &c_string(&name, rel)?) {
        Ok(stat) => stat,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(sync_io_error(rel, "cannot inspect source entry", &e)),
    };
    let mut observed = observed_from_stat(name, &stat);
    #[cfg(target_os = "macos")]
    {
        if observed.name.as_bytes().starts_with(b"._") && Filesystem::detect(&parent).fat_family() {
            if filesystem::apple_double(&parent, &observed) {
                return Err(SyncError::at(
                    rel,
                    "copy the associated file with -X, not its AppleDouble sidecar",
                ));
            }
            return Ok(Some(observed));
        }
        if preserve_xattrs {
            read_link_attrs(&parent, &mut observed, rel)?;
        }
    }
    if (preserve_xattrs || preserve_acls) && matches!(observed.kind, Kind::File | Kind::Directory) {
        match open_at(
            &parent,
            &observed.name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        ) {
            Ok(child) => {
                observed.xattrs =
                    read_xattrs_and_acls_fd(&child, preserve_xattrs, preserve_acls, rel)?;
            }
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
            Err(error) => {
                return Err(sync_io_error(rel, "cannot open source entry", &error));
            }
        }
    }
    Ok(Some(observed))
}

pub(super) fn read_link_at(parent: &File, name: &OsStr, rel: &Path) -> Result<PathBuf, SyncError> {
    let c = c_string(name, rel)?;
    let mut buffer = vec![0u8; 256];
    loop {
        let rc = unsafe {
            libc::readlinkat(
                parent.as_raw_fd(),
                c.as_ptr(),
                buffer.as_mut_ptr() as *mut libc::c_char,
                buffer.len(),
            )
        };
        if rc < 0 {
            return Err(sync_io_error(
                rel,
                "cannot read symlink target",
                &io::Error::last_os_error(),
            ));
        }
        let len = rc as usize;
        if len < buffer.len() {
            buffer.truncate(len);
            return Ok(PathBuf::from(OsString::from_vec(buffer)));
        }
        buffer.resize(buffer.len() * 2, 0);
    }
}

fn c_string_io(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name contains NUL"))
}

fn create_at(dir: &File, name: &OsStr, mode: u32) -> io::Result<File> {
    let c = c_string_io(name)?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            c.as_ptr(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

pub(super) fn rename_spelling(
    dir: &File,
    old: &OsStr,
    new: &OsStr,
    _: &Observed,
) -> io::Result<()> {
    rename_at(dir, old, dir, new)
}

pub(super) fn rename_at(dir: &File, from: &OsStr, to_dir: &File, to: &OsStr) -> io::Result<()> {
    let from_c = c_string_io(from)?;
    let to_c = c_string_io(to)?;
    let rc = unsafe {
        libc::renameat(
            dir.as_raw_fd(),
            from_c.as_ptr(),
            to_dir.as_raw_fd(),
            to_c.as_ptr(),
        )
    };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) fn remove_at(dir: &File, name: &OsStr, kind: Kind) -> io::Result<()> {
    let flags = if kind == Kind::Directory {
        libc::AT_REMOVEDIR
    } else {
        0
    };
    let c = c_string_io(name)?;
    let rc = unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), flags) };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) fn create_directory_at(dir: &File, name: &OsStr, mode: u32) -> io::Result<()> {
    let c = c_string_io(name)?;
    let rc = unsafe { libc::mkdirat(dir.as_raw_fd(), c.as_ptr(), mode as libc::mode_t) };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn symlink_at(target: &Path, dir: &File, name: &OsStr) -> io::Result<()> {
    let target_c = c_string_io(target.as_os_str())?;
    let c = c_string_io(name)?;
    let rc = unsafe { libc::symlinkat(target_c.as_ptr(), dir.as_raw_fd(), c.as_ptr()) };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn hardlink_at(from_dir: &File, from: &OsStr, to_dir: &File, to: &OsStr) -> io::Result<()> {
    let from_c = c_string_io(from)?;
    let to_c = c_string_io(to)?;
    let rc = unsafe {
        libc::linkat(
            from_dir.as_raw_fd(),
            from_c.as_ptr(),
            to_dir.as_raw_fd(),
            to_c.as_ptr(),
            0,
        )
    };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn raw_fsetxattr(
    fd: libc::c_int,
    name: *const libc::c_char,
    value: *const libc::c_void,
    size: libc::size_t,
) -> libc::c_int {
    unsafe { libc::fsetxattr(fd, name, value, size, 0, 0) }
}
#[cfg(not(target_os = "macos"))]
fn raw_fsetxattr(
    fd: libc::c_int,
    name: *const libc::c_char,
    value: *const libc::c_void,
    size: libc::size_t,
) -> libc::c_int {
    unsafe { libc::fsetxattr(fd, name, value, size, 0) }
}

#[cfg(target_os = "macos")]
fn raw_fremovexattr(fd: libc::c_int, name: *const libc::c_char) -> libc::c_int {
    unsafe { libc::fremovexattr(fd, name, 0) }
}
#[cfg(not(target_os = "macos"))]
fn raw_fremovexattr(fd: libc::c_int, name: *const libc::c_char) -> libc::c_int {
    unsafe { libc::fremovexattr(fd, name) }
}

fn set_xattr_fd(file: &File, name: &OsStr, value: &[u8], rel: &Path) -> Result<(), SyncError> {
    let c = c_string(name, rel)?;
    let rc = raw_fsetxattr(
        file.as_raw_fd(),
        c.as_ptr(),
        value.as_ptr() as *const libc::c_void,
        value.len(),
    );
    if rc != 0 {
        return Err(sync_io_error(
            rel,
            &format!("cannot set extended attribute {name:?} on destination"),
            &io::Error::last_os_error(),
        ));
    }
    Ok(())
}

fn remove_xattr_fd(file: &File, name: &OsStr, rel: &Path) -> Result<(), SyncError> {
    let c = c_string(name, rel)?;
    let rc = raw_fremovexattr(file.as_raw_fd(), c.as_ptr());
    if rc != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(XATTR_NO_ATTR) {
            return Ok(());
        }
        return Err(sync_io_error(
            rel,
            "cannot remove extended attribute",
            &error,
        ));
    }
    Ok(())
}

pub(super) fn sync_xattrs_fd(
    file: &File,
    desired: &[(OsString, Vec<u8>)],
    preserve_xattrs: bool,
    preserve_acls: bool,
    rel: &Path,
) -> Result<(), SyncError> {
    if !preserve_xattrs && !preserve_acls {
        return Ok(());
    }
    let managed = |name: &OsStr| {
        let acl = is_acl_xattr(name);
        (acl && preserve_acls) || (!acl && preserve_xattrs)
    };
    let mut existing_names = list_xattrs_fd(file, rel)?;
    if preserve_acls {
        for acl in ACL_XATTR_NAMES {
            let name = OsString::from(acl);
            if !existing_names.contains(&name) && get_xattr_fd(file, &name, rel)?.is_some() {
                existing_names.push(name);
            }
        }
    }
    // Apply requested values before pruning stale ones. In particular, an
    // unsupported foreign namespace must not erase existing attributes first.
    let mut stale: HashSet<_> = existing_names
        .into_iter()
        .filter(|name| managed(name))
        .collect();
    for (name, value) in desired {
        if !managed(name) {
            continue;
        }
        if !stale.remove(name)
            || get_xattr_fd(file, name, rel)?.as_deref() != Some(value.as_slice())
        {
            set_xattr_fd(file, name, value, rel)?;
        }
    }
    for name in stale {
        remove_xattr_fd(file, &name, rel)?;
    }
    Ok(())
}

pub(super) fn set_mode(file: &File, mode: u32, rel: &Path) -> Result<(), SyncError> {
    let rc = unsafe { libc::fchmod(file.as_raw_fd(), (mode & 0o7777) as libc::mode_t) };
    if rc != 0 {
        return Err(sync_io_error(
            rel,
            "cannot apply permissions",
            &io::Error::last_os_error(),
        ));
    }
    Ok(())
}

pub(super) fn set_mode_at(
    dir: &File,
    name: &OsStr,
    mode: u32,
    rel: &Path,
) -> Result<(), SyncError> {
    let c = c_string(name, rel)?;
    let rc = unsafe {
        libc::fchmodat(
            dir.as_raw_fd(),
            c.as_ptr(),
            (mode & 0o7777) as libc::mode_t,
            0,
        )
    };
    if rc != 0 {
        return Err(sync_io_error(
            rel,
            "cannot apply directory permissions",
            &io::Error::last_os_error(),
        ));
    }
    Ok(())
}

pub(super) fn current_umask() -> u32 {
    unsafe {
        let mask = libc::umask(0);
        libc::umask(mask);
        mask as u32
    }
}

fn system_time_timespec(time: SystemTime) -> libc::timespec {
    let (seconds, nanos) = time_parts(time);
    libc::timespec {
        tv_sec: seconds as _,
        tv_nsec: nanos as libc::c_long,
    }
}

fn omit_timespec() -> libc::timespec {
    libc::timespec {
        tv_sec: 0,
        tv_nsec: libc::UTIME_OMIT,
    }
}

pub(super) fn set_modified_at(
    dir: &File,
    name: &OsStr,
    time: SystemTime,
    rel: &Path,
) -> Result<(), SyncError> {
    let c = c_string(name, rel)?;
    let times = [omit_timespec(), system_time_timespec(time)];
    let rc = unsafe {
        libc::utimensat(
            dir.as_raw_fd(),
            c.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        Err(sync_io_error(
            rel,
            "cannot apply timestamp",
            &io::Error::last_os_error(),
        ))
    } else {
        Ok(())
    }
}

// The guard owns the temporary name, not the writable file. Unix closes the
// file before publication. A handle-based backend can retain its own handle.
pub(super) struct Stage<'a> {
    parent: &'a File,
    name: OsString,
    published: bool,
}

impl<'a> Stage<'a> {
    fn create<T>(
        parent: &'a File,
        counter: &mut u64,
        prefix: &str,
        create: impl Fn(&OsStr) -> io::Result<T>,
    ) -> io::Result<(Self, T)> {
        let pid = std::process::id();
        loop {
            let name = OsString::from(format!(".sy-stage-{prefix}{pid}-{counter}"));
            *counter += 1;
            match create(&name) {
                Ok(value) => {
                    return Ok((
                        Self {
                            parent,
                            name,
                            published: false,
                        },
                        value,
                    ))
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    pub(super) fn file(parent: &'a File, counter: &mut u64) -> io::Result<(Self, File)> {
        Self::create(parent, counter, "", |name| create_at(parent, name, 0o600))
    }

    pub(super) fn hardlink(
        parent: &'a File,
        counter: &mut u64,
        from: &File,
        source: &OsStr,
    ) -> io::Result<Self> {
        Self::create(parent, counter, "linkfile-", |name| {
            hardlink_at(from, source, parent, name)
        })
        .map(|(stage, ())| stage)
    }

    pub(super) fn symlink(parent: &'a File, counter: &mut u64, target: &Path) -> io::Result<Self> {
        Self::create(parent, counter, "link-", |name| {
            symlink_at(target, parent, name)
        })
        .map(|(stage, ())| stage)
    }

    pub(super) fn name(&self) -> &OsStr {
        &self.name
    }

    pub(super) fn publish(mut self, destination: &OsStr) -> io::Result<()> {
        rename_at(self.parent, &self.name, self.parent, destination)?;
        self.published = true;
        Ok(())
    }
}

impl Drop for Stage<'_> {
    fn drop(&mut self) {
        if !self.published {
            // All staged entries are non-directories, including symbolic links.
            let _ = remove_at(self.parent, &self.name, Kind::File);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_publication_cleans_only_the_owned_name() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let parent = open_root_fd(root).unwrap();
        let collision = root.join(format!(".sy-stage-{}-0", std::process::id()));
        fs::write(&collision, b"unrelated").unwrap();
        fs::create_dir(root.join("occupied")).unwrap();
        let mut counter = 0;
        let (stage, file) = Stage::file(&parent, &mut counter).unwrap();
        drop(file);
        let link = Stage::hardlink(&parent, &mut counter, &parent, stage.name()).unwrap();
        let symlink = Stage::symlink(&parent, &mut counter, Path::new("occupied")).unwrap();
        for entry in [stage, link, symlink] {
            let path = root.join(entry.name());
            assert!(entry.publish(OsStr::new("occupied")).is_err());
            assert_eq!(
                fs::symlink_metadata(path).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
        assert!(root.join("occupied").is_dir());
        assert_eq!(fs::read(collision).unwrap(), b"unrelated");
    }
}
