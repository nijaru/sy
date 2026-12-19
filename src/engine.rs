//! Destination-side file synchronization.
//!
//! The destination reconciles one directory at a time: list both
//! sides, merge by name, publish ready files immediately (staged
//! rename in the destination directory), and apply directory
//! metadata postorder. The source side is a `SourceAccess` (local
//! filesystem or remote wire); the destination is always local to
//! the process running this engine. A late error stops admission
//! but keeps already-published independent work.

mod deferred;
mod filesystem;
mod listing;
use deferred::Deferred;
use filesystem::Filesystem;
pub(crate) use listing::{Listing, OrderedListing, WINDOW_ENTRIES};
use listing::{NameOrder, Sorter};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct Options {
    pub dry_run: bool,
    pub preserve_times: bool,
    pub preserve_permissions: bool,
    pub preserve_hardlinks: bool,
    pub preserve_xattrs: bool,
    pub preserve_acls: bool,
    pub delta: bool,
    pub compress: bool,
    pub backup: bool,
    pub backup_dir: Option<PathBuf>,
    pub backup_suffix: String,
    pub remove_source_files: bool,
    pub verbose: bool,
    pub ignore_existing: bool,
    pub existing_only: bool,
    pub update_only: bool,
    pub size_only: bool,
    pub ignore_times: bool,
    pub modify_window_seconds: u64,
    pub delete: bool,
    pub delete_excluded: bool,
    pub max_delete: Option<u64>,
    pub rules: Vec<FilterRule>,
    pub cancelled: Arc<AtomicBool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterRule {
    pub include: bool,
    pub pattern: String,
    /// Path prefix relative to the sync root where this rule applies;
    /// empty applies everywhere. Used by per-mount ignore files.
    pub scope: PathBuf,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            dry_run: false,
            preserve_times: false,
            preserve_permissions: false,
            preserve_hardlinks: false,
            preserve_xattrs: false,
            preserve_acls: false,
            delta: true,
            compress: false,
            backup: false,
            backup_dir: None,
            backup_suffix: "~".to_string(),
            remove_source_files: false,
            verbose: false,
            ignore_existing: false,
            existing_only: false,
            update_only: false,
            size_only: false,
            ignore_times: false,
            modify_window_seconds: 0,
            delete: false,
            delete_excluded: false,
            max_delete: None,
            rules: Vec::new(),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub files_scanned: u64,
    pub files_created: u64,
    pub files_updated: u64,
    pub files_skipped: u64,
    pub entries_deleted: u64,
    pub backups: u64,
    pub sources_removed: u64,
    pub dirs_created: u64,
    pub bytes_transferred: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncError {
    pub path: PathBuf,
    pub message: String,
}

impl SyncError {
    pub fn at(path: &Path, message: impl Into<String>) -> Self {
        Self {
            path: path.to_path_buf(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.path.as_os_str().is_empty() {
            write!(formatter, "{}", self.message)
        } else {
            write!(formatter, "{}: {}", self.path.display(), self.message)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub stats: Stats,
    pub error: Option<SyncError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    File,
    Directory,
    Symlink,
    Special,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Observed {
    pub name: OsString,
    pub kind: Kind,
    pub size: u64,
    pub modified_seconds: i64,
    pub modified_nanoseconds: u32,
    pub mode: u32,
    pub nlink: u64,
    pub xattrs: Vec<(OsString, Vec<u8>)>,
    pub identity: Option<FileIdentity>,
}

impl Observed {
    fn on_device(&self, device: Option<u64>) -> bool {
        self.identity.is_some_and(|id| Some(id.0) == device)
    }

    pub fn modified(&self) -> SystemTime {
        time_from_parts(self.modified_seconds, self.modified_nanoseconds)
    }
    fn from_metadata(name: OsString, meta: &fs::Metadata) -> Self {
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

pub fn time_parts(time: SystemTime) -> (i64, u32) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => (duration.as_secs() as i64, duration.subsec_nanos()),
        Err(error) => {
            let duration = error.duration();
            // Match stat's normalized timespec, including exact seconds
            // before the epoch (tv_nsec must never be 1_000_000_000).
            let nanos = duration.subsec_nanos();
            if nanos == 0 {
                (duration.as_secs().wrapping_neg() as i64, 0)
            } else {
                (-(duration.as_secs() as i64) - 1, 1_000_000_000 - nanos)
            }
        }
    }
}

pub fn time_from_parts(seconds: i64, nanos: u32) -> SystemTime {
    if seconds >= 0 {
        UNIX_EPOCH + Duration::new(seconds as u64, nanos)
    } else {
        UNIX_EPOCH
            - Duration::new(
                (-seconds - 1) as u64,
                1_000_000_000u32.saturating_sub(nanos),
            )
    }
}

/// Parent directory of `path`, treating a bare relative filename's
/// empty parent as the current directory.
pub fn parent_or_current(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

fn normalize_directory_argument(path: &Path) -> PathBuf {
    if path.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        path.to_path_buf()
    }
}

fn lexical_absolute(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = normalized.pop();
            }
            Component::Normal(name) => normalized.push(name),
        }
    }
    Some(normalized)
}

/// Resolve symlinks in the existing prefix of `path` and append any
/// missing components lexically. Used for overlap checks before the
/// destination exists.
fn resolve_path(path: &Path) -> Option<PathBuf> {
    let normalized = lexical_absolute(path)?;
    let mut current = normalized.as_path();
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        if let Ok(mut canonical) = fs::canonicalize(current) {
            for part in tail.iter().rev() {
                canonical.push(part);
            }
            return Some(canonical);
        }
        let name = current.file_name()?.to_os_string();
        tail.push(name);
        current = current.parent()?;
    }
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn ensure_no_overlap(
    source: &Path,
    destination_target: &Path,
    destination_root: &Path,
    options: &Options,
) -> Result<(), SyncError> {
    let Some(source_path) = resolve_path(source) else {
        return Ok(());
    };
    if let Some(target_path) = resolve_path(destination_target) {
        if paths_overlap(&source_path, &target_path) {
            return Err(SyncError::at(
                source,
                format!(
                    "source and destination overlap: {} and {}",
                    source.display(),
                    destination_target.display()
                ),
            ));
        }
    }
    if options.backup {
        if let Some(dir) = &options.backup_dir {
            let backup_root = if dir.is_absolute() {
                dir.clone()
            } else {
                destination_root.join(dir)
            };
            let Some(backup_path) = resolve_path(&backup_root) else {
                return Ok(());
            };
            if let Some(root_path) = resolve_path(destination_root) {
                if backup_path == root_path {
                    return Err(SyncError::at(
                        source,
                        "backup directory must not be the destination directory",
                    ));
                }
            }
            if paths_overlap(&source_path, &backup_path) {
                return Err(SyncError::at(
                    source,
                    format!(
                        "backup directory overlaps source: {} and {}",
                        backup_root.display(),
                        source.display()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Device and inode on one filesystem host. File contents are hashed separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct FileIdentity(u64, u64);

pub fn metadata_identity(meta: &fs::Metadata) -> FileIdentity {
    FileIdentity(meta.dev(), meta.ino())
}

/// Reject relative paths that could escape a held root directory.
/// `CurDir` components are harmless and accepted; every other
/// component must be a plain name.
pub(crate) fn validate_rel(rel: &Path) -> Result<(), SyncError> {
    for component in rel.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SyncError::at(rel, "path escapes its root directory"));
            }
        }
    }
    Ok(())
}

fn sync_io_error(rel: &Path, context: &str, error: &io::Error) -> SyncError {
    SyncError::at(rel, format!("{context}: {error}"))
}

fn c_string(name: &OsStr, rel: &Path) -> Result<CString, SyncError> {
    CString::new(name.as_bytes())
        .map_err(|_| SyncError::at(rel, "path component contains a NUL byte"))
}

pub(crate) fn open_root_fd(root: &Path) -> io::Result<File> {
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

fn normal_components(rel: &Path) -> Vec<OsString> {
    rel.components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_os_string()),
            _ => None,
        })
        .collect()
}

fn open_rel_dir(root: &File, rel: &Path) -> Result<File, SyncError> {
    validate_rel(rel)?;
    let mut current = open_at(
        root,
        OsStr::new("."),
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
    )
    .map_err(|error| sync_io_error(rel, "cannot open source directory", &error))?;
    for name in normal_components(rel) {
        current = open_at(
            &current,
            &name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
        .map_err(|error| sync_io_error(rel, "cannot open source directory", &error))?;
    }
    Ok(current)
}

fn open_rel_parent_and_name(root: &File, rel: &Path) -> Result<(File, OsString), SyncError> {
    validate_rel(rel)?;
    let names = normal_components(rel);
    let Some(name) = names.last().cloned() else {
        return Err(SyncError::at(rel, "source path has no final component"));
    };
    let mut current = root
        .try_clone()
        .map_err(|error| sync_io_error(rel, "cannot open source directory", &error))?;
    for parent in &names[..names.len() - 1] {
        current = open_at(
            &current,
            parent,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
        .map_err(|error| sync_io_error(rel, "cannot open source directory", &error))?;
    }
    Ok((current, name))
}

pub(crate) fn open_rel_file(root: &File, rel: &Path) -> Result<File, SyncError> {
    let (parent, name) = open_rel_parent_and_name(root, rel)?;
    open_at(
        &parent,
        &name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
    )
    .map_err(|error| sync_io_error(rel, "cannot open source file", &error))
}

pub(crate) fn open_root_relative_file(root: &Path, rel: &Path) -> Result<File, SyncError> {
    validate_rel(rel)?;
    let root_fd = open_root_fd(root)
        .map_err(|error| sync_io_error(rel, "cannot open source root", &error))?;
    open_rel_file(&root_fd, rel)
}

fn stat_at(dir: &File, name: &OsStr, rel: &Path) -> Result<libc::stat, SyncError> {
    stat_at_cstr(dir, &c_string(name, rel)?, rel)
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

fn read_xattrs_and_acls_fd(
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
fn open_symlink(dir: &File, name: &OsStr, rel: &Path) -> Result<File, SyncError> {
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
fn read_link_attrs(dir: &File, entry: &mut Observed, rel: &Path) -> Result<(), SyncError> {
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

fn read_dir_fd(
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

fn list_immediate_fd(
    root_fd: &File,
    rel: &Path,
    preserve_xattrs: bool,
    preserve_acls: bool,
    cancelled: &AtomicBool,
) -> Result<Listing, SyncError> {
    validate_rel(rel)?;
    let dir = open_rel_dir(root_fd, rel)?;
    read_dir_fd(&dir, rel, preserve_xattrs, preserve_acls, cancelled)
}

fn observe_dir_fd(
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

pub(crate) fn observe_entry_fd(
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

pub(crate) fn observe_entry_root_relative(
    root: &Path,
    rel: &Path,
    preserve_xattrs: bool,
    preserve_acls: bool,
) -> Result<Option<Observed>, SyncError> {
    validate_rel(rel)?;
    let root_fd = open_root_fd(root)
        .map_err(|error| sync_io_error(rel, "cannot open source root", &error))?;
    observe_entry_fd(&root_fd, rel, preserve_xattrs, preserve_acls)
}

pub(crate) fn observe_root_relative(
    root: &Path,
    rel: &Path,
    preserve_xattrs: bool,
    preserve_acls: bool,
) -> Result<Observed, SyncError> {
    validate_rel(rel)?;
    let root_fd = open_root_fd(root)
        .map_err(|error| sync_io_error(rel, "cannot open source root", &error))?;
    let dir = open_rel_dir(&root_fd, rel)?;
    observe_dir_fd(&dir, rel, preserve_xattrs, preserve_acls)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourceStamp {
    identity: FileIdentity,
    size: u64,
    seconds: i64,
    nanos: u32,
    symlink: bool,
}

impl SourceStamp {
    fn capture(entry: &Observed) -> Option<Self> {
        Some(Self {
            identity: entry.identity?,
            size: entry.size,
            seconds: entry.modified_seconds,
            nanos: entry.modified_nanoseconds,
            symlink: match entry.kind {
                Kind::File => false,
                Kind::Symlink => true,
                _ => return None,
            },
        })
    }
}

fn removal_digest(
    parent: &File,
    name: &OsStr,
    rel: &Path,
    symlink: bool,
) -> Result<[u8; 32], SyncError> {
    if symlink {
        let target = read_link_at(parent, name, rel)?;
        return Ok(*blake3::hash(target.as_os_str().as_bytes()).as_bytes());
    }
    let mut file = open_at(
        parent,
        name,
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    )
    .map_err(|e| sync_io_error(rel, "cannot open file for removal check", &e))?;
    let meta = file
        .metadata()
        .map_err(|e| sync_io_error(rel, "cannot inspect file for removal check", &e))?;
    if !meta.is_file() {
        return Err(SyncError::at(
            rel,
            "expected regular file for removal check",
        ));
    }
    let mut hash = blake3::Hasher::new();
    hash.update_reader(&mut file)
        .map_err(|e| sync_io_error(rel, "cannot verify file for removal", &e))?;
    Ok(*hash.finalize().as_bytes())
}

fn remove_rel_entry(
    root: &File,
    rel: &Path,
    expected: &SourceStamp,
    digest: [u8; 32],
) -> Result<(), SyncError> {
    let (parent, name) = open_rel_parent_and_name(root, rel)?;
    let check = || {
        let entry = observed_from_stat(name.clone(), &stat_at(&parent, &name, rel)?);
        if SourceStamp::capture(&entry).as_ref() != Some(expected) {
            return Err(SyncError::at(rel, "source changed before removal"));
        }
        Ok(())
    };
    check()?;
    if removal_digest(&parent, &name, rel, expected.symlink)? != digest {
        return Err(SyncError::at(
            rel,
            "source and destination differ; refusing removal",
        ));
    }
    check()?;
    #[cfg(target_os = "macos")]
    if Filesystem::detect(&parent).fat_family() {
        filesystem::protect_sidecar(&parent, &name, rel)?;
    }
    unlinkat_fd(&parent, &name, 0).map_err(|e| sync_io_error(rel, "cannot remove source file", &e))
}

pub(crate) fn remove_root_relative_entry(
    root: &Path,
    rel: &Path,
    expected: &SourceStamp,
    digest: [u8; 32],
) -> Result<(), SyncError> {
    validate_rel(rel)?;
    let root_fd = open_root_fd(root)
        .map_err(|error| sync_io_error(rel, "cannot open source root", &error))?;
    remove_rel_entry(&root_fd, rel, expected, digest)
}

pub(crate) fn read_rel_link(root: &File, rel: &Path) -> Result<PathBuf, SyncError> {
    let (parent, name) = open_rel_parent_and_name(root, rel)?;
    read_link_at(&parent, &name, rel)
}

fn read_link_at(parent: &File, name: &OsStr, rel: &Path) -> Result<PathBuf, SyncError> {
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

pub(crate) fn read_root_relative_link(root: &Path, rel: &Path) -> Result<PathBuf, SyncError> {
    validate_rel(rel)?;
    let root_fd = open_root_fd(root)
        .map_err(|error| sync_io_error(rel, "cannot open source root", &error))?;
    read_rel_link(&root_fd, rel)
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

fn renameat_fd(dir: &File, from: &OsStr, to_dir: &File, to: &OsStr) -> io::Result<()> {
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

fn unlinkat_fd(dir: &File, name: &OsStr, flags: libc::c_int) -> io::Result<()> {
    let c = c_string_io(name)?;
    let rc = unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), flags) };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn mkdirat_fd(dir: &File, name: &OsStr, mode: u32) -> io::Result<()> {
    let c = c_string_io(name)?;
    let rc = unsafe { libc::mkdirat(dir.as_raw_fd(), c.as_ptr(), mode as libc::mode_t) };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn symlinkat_fd(target: &Path, dir: &File, name: &OsStr) -> io::Result<()> {
    let target_c = c_string_io(target.as_os_str())?;
    let c = c_string_io(name)?;
    let rc = unsafe { libc::symlinkat(target_c.as_ptr(), dir.as_raw_fd(), c.as_ptr()) };
    if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn linkat_fd(from_dir: &File, from: &OsStr, to_dir: &File, to: &OsStr) -> io::Result<()> {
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

fn xattrs_match(left: &[(OsString, Vec<u8>)], right: &[(OsString, Vec<u8>)]) -> bool {
    left.len() == right.len()
        && left.iter().all(|(name, value)| {
            right
                .iter()
                .any(|(other_name, other_value)| other_name == name && other_value == value)
        })
}

fn sync_xattrs_fd(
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

fn fchmod_fd(file: &File, mode: u32, rel: &Path) -> Result<(), SyncError> {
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

fn fchmodat_fd(dir: &File, name: &OsStr, mode: u32, rel: &Path) -> Result<(), SyncError> {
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

fn current_umask() -> u32 {
    unsafe {
        let mask = libc::umask(0);
        libc::umask(mask);
        mask as u32
    }
}

fn new_entry_mode(source_mode: u32, preserve_permissions: bool, umask: u32) -> u32 {
    if preserve_permissions {
        source_mode & 0o7777
    } else {
        source_mode & 0o777 & !umask
    }
}

pub const DELTA_MIN_BYTES: u64 = 1024 * 1024;
pub(crate) const BATCH_FILES: usize = 4096;
pub(crate) const BATCH_BYTES: u64 = 4 * 1024 * 1024;
const BATCH_PATH_BYTES: usize = 1024 * 1024;

#[derive(PartialEq, Eq)]
enum FileAction {
    Skip,
    Conflict,
    QuickMatch,
    Copy,
}

pub(crate) const MAX_CHUNK_BYTES: usize = 64 * 1024;

pub(crate) fn zero_chunk(data: &[u8]) -> bool {
    data.len() == MAX_CHUNK_BYTES && data.iter().all(|&byte| byte == 0)
}

/// Only for newly created, sequential staging files. Seeking over the last
/// chunk alone would leave a shorter file, so explicitly extend it instead.
pub(crate) fn write_stage_chunk(
    stage: &mut File,
    data: &[u8],
    offset: u64,
    size: u64,
) -> io::Result<()> {
    if !zero_chunk(data) {
        return stage.write_all(data);
    }
    let end = offset + data.len() as u64;
    if end == size {
        stage.set_len(size)
    } else {
        stage.seek(SeekFrom::Start(end)).map(|_| ())
    }
}

pub trait SourceInput {
    fn read_chunk(&mut self, buffer: &mut [u8]) -> Result<usize, SyncError>;
    fn finish(&mut self, observed: &Observed) -> Result<(), SyncError>;
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FileRequest {
    pub(crate) rel: Vec<u8>,
    pub(crate) identity: Option<FileIdentity>,
    pub(crate) size: u64,
    pub(crate) modified: (i64, u32),
}

impl FileRequest {
    pub(crate) fn new(rel: PathBuf, observed: &Observed) -> Self {
        Self {
            rel: rel.into_os_string().into_vec(),
            identity: observed.identity,
            size: observed.size,
            modified: (observed.modified_seconds, observed.modified_nanoseconds),
        }
    }
}

struct FileBatch {
    files: Vec<FileRequest>,
    remaining: u64,
    path_bytes: usize,
}

fn matching_entry<'a>(
    dest: &mut std::iter::Peekable<impl Iterator<Item = &'a Observed>>,
    source: &Observed,
    order: NameOrder,
) -> Option<&'a Observed> {
    while dest
        .peek()
        .is_some_and(|entry| order.compare(&entry.name, &source.name).is_lt())
    {
        dest.next();
    }
    dest.next_if(|entry| order.compare(&entry.name, &source.name).is_eq())
}

pub trait SourceAccess {
    /// Request these whole files together. The next opens consume them in
    /// order, with the normal per-file checks and publication boundaries.
    fn request_files(&mut self, _dir: &Path, _files: Vec<FileRequest>) -> Result<(), SyncError> {
        Ok(())
    }
    fn batches_files(&self) -> bool {
        false
    }
    fn files_pending(&self) -> bool {
        false
    }
    /// Inspect upcoming listings without advancing the walk or surfacing a
    /// later discovery failure. Only complete, successful listings qualify.
    fn prefetched_dir(&self, _index: usize, _rel: &Path) -> Option<&[Observed]> {
        None
    }
    /// The normal unfiltered walk visits every source directory in raw-name
    /// depth-first order. Only then may a source read ahead across listings.
    fn enable_directory_readahead(&mut self) {}
    fn list_dir(&mut self, rel: &Path) -> Result<Vec<Observed>, SyncError>;
    fn listing(&mut self, rel: &Path, _cancelled: &AtomicBool) -> Result<Listing, SyncError> {
        self.list_dir(rel).map(Listing::memory)
    }
    fn observe(&mut self, rel: &Path) -> Result<Option<Observed>, SyncError>;
    /// Observe one named entry without listing its parent. The
    /// default falls back to listing; local and remote sources
    /// override it so single-file operands stay O(1) in the
    /// parent directory size and never touch siblings.
    fn observe_entry(&mut self, rel: &Path) -> Result<Option<Observed>, SyncError> {
        let Some(name) = rel.file_name() else {
            return Err(SyncError::at(rel, "source path has no final component"));
        };
        let parent = rel.parent().unwrap_or(Path::new(""));
        Ok(self
            .list_dir(parent)?
            .into_iter()
            .find(|entry| entry.name == name))
    }
    fn root_ignore_rules(&mut self, _source_rel: &Path) -> Result<Vec<FilterRule>, SyncError> {
        Ok(Vec::new())
    }
    fn open_file(
        &mut self,
        rel: &Path,
        observed: &Observed,
    ) -> Result<Box<dyn SourceInput>, SyncError>;
    fn read_link(&mut self, rel: &Path) -> Result<PathBuf, SyncError>;
    fn remove_source_file(
        &mut self,
        rel: &Path,
        _expected: &SourceStamp,
        _digest: [u8; 32],
    ) -> Result<(), SyncError> {
        Err(SyncError::at(rel, "source removal not supported"))
    }
    fn supports_delta(&self) -> bool {
        false
    }
    fn try_delta(
        &mut self,
        _rel: &Path,
        _observed: &Observed,
        _basis: &mut File,
        _stage: &mut File,
    ) -> Option<Result<u64, SyncError>> {
        None
    }
}

/// POSIX ACLs ride as the `system.posix_acl_*` pseudo-xattrs on
/// Linux. Other platforms either expose no such names (reads fail
/// and are skipped) or use a different store this build does not
/// translate.
pub const ACL_XATTR_NAMES: [&str; 2] = ["system.posix_acl_access", "system.posix_acl_default"];

const MAX_IGNORE_BYTES: u64 = 1024 * 1024;

pub(crate) fn parse_ignore_rules(data: &[u8], path: &Path) -> Result<Vec<FilterRule>, SyncError> {
    let text = std::str::from_utf8(data)
        .map_err(|_| SyncError::at(path, "ignore file is not valid UTF-8"))?;
    let mut rules = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (include, pattern) = match line.strip_prefix('!') {
            Some(rest) => (true, rest.trim_start()),
            None => (false, line),
        };
        if pattern.is_empty() {
            return Err(SyncError::at(path, "ignore pattern is empty"));
        }
        rules.push(FilterRule {
            include,
            pattern: pattern.to_string(),
            scope: PathBuf::new(),
        });
    }
    Ok(rules)
}

fn read_ignore_at(root: &File, rel: &Path) -> Result<Option<Vec<u8>>, SyncError> {
    let dir = open_rel_dir(root, rel)?;
    let ignore_rel = rel.join(".syignore");
    let file = match open_at(
        &dir,
        OsStr::new(".syignore"),
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
    ) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(sync_io_error(
                &ignore_rel,
                "cannot open ignore file",
                &error,
            ))
        }
    };
    let meta = file
        .metadata()
        .map_err(|error| sync_io_error(&ignore_rel, "cannot inspect ignore file", &error))?;
    if !meta.is_file() {
        return Err(SyncError::at(
            &ignore_rel,
            "ignore file is not a regular file",
        ));
    }
    let mut buffer = Vec::new();
    let mut limited = file.take(MAX_IGNORE_BYTES + 1);
    limited
        .read_to_end(&mut buffer)
        .map_err(|error| sync_io_error(&ignore_rel, "cannot read ignore file", &error))?;
    if buffer.len() as u64 > MAX_IGNORE_BYTES {
        return Err(SyncError::at(&ignore_rel, "ignore file is too large"));
    }
    Ok(Some(buffer))
}

pub(crate) fn read_root_ignore_bytes(
    root: &Path,
    rel: &Path,
) -> Result<Option<Vec<u8>>, SyncError> {
    validate_rel(rel)?;
    let root_fd = open_root_fd(root)
        .map_err(|error| sync_io_error(rel, "cannot open source root", &error))?;
    read_ignore_at(&root_fd, rel)
}

pub fn list_immediate(
    root: &Path,
    rel: &Path,
    preserve_xattrs: bool,
    preserve_acls: bool,
) -> Result<Vec<Observed>, SyncError> {
    scan_immediate(
        root,
        rel,
        preserve_xattrs,
        preserve_acls,
        &AtomicBool::new(false),
    )?
    .collect()
}

pub(crate) fn scan_immediate(
    root: &Path,
    rel: &Path,
    preserve_xattrs: bool,
    preserve_acls: bool,
    cancelled: &AtomicBool,
) -> Result<Listing, SyncError> {
    validate_rel(rel)?;
    let root_fd =
        open_root_fd(root).map_err(|error| sync_io_error(rel, "cannot list directory", &error))?;
    list_immediate_fd(&root_fd, rel, preserve_xattrs, preserve_acls, cancelled)
}

fn list_local(dir: &Path, rel: &Path) -> Result<Vec<Observed>, SyncError> {
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(SyncError::at(
                rel,
                format!("cannot list destination directory: {error}"),
            ));
        }
    };
    let mut entries = Vec::new();
    for entry in read {
        let entry = entry.map_err(|error| {
            SyncError::at(rel, format!("cannot read destination entry: {error}"))
        })?;
        let meta = fs::symlink_metadata(entry.path()).map_err(|error| {
            SyncError::at(rel, format!("cannot inspect destination entry: {error}"))
        })?;
        entries.push(Observed::from_metadata(entry.file_name(), &meta));
    }
    entries.sort_by(|left, right| left.name.as_bytes().cmp(right.name.as_bytes()));
    Ok(entries)
}

pub struct LocalAccess {
    root_fd: Option<File>,
    preserve_xattrs: bool,
    preserve_acls: bool,
    dir_cache: Option<(PathBuf, File)>,
}

impl LocalAccess {
    pub fn new(root: &Path, preserve_xattrs: bool) -> Self {
        Self::with_acls(root, preserve_xattrs, false)
    }

    pub fn with_acls(root: &Path, preserve_xattrs: bool, preserve_acls: bool) -> Self {
        Self {
            root_fd: open_root_fd(root).ok(),
            preserve_xattrs,
            preserve_acls,
            dir_cache: None,
        }
    }

    fn root_fd(&self, rel: &Path) -> Result<&File, SyncError> {
        self.root_fd
            .as_ref()
            .ok_or_else(|| SyncError::at(rel, "cannot open source root"))
    }

    /// Parent directory FD for `rel`, reusing the most recently
    /// opened parent. Directory processing handles files grouped
    /// by parent, so this turns per-file O(depth) re-walks into
    /// one walk per directory. The held FD pins the directory
    /// inode for the rest of the run.
    fn parent_fd(&mut self, rel: &Path) -> Result<(File, OsString), SyncError> {
        let parent = rel.parent().unwrap_or(Path::new(""));
        if let Some((cached_rel, fd)) = &self.dir_cache {
            if cached_rel == parent {
                if let (Ok(cloned), Some(name)) = (fd.try_clone(), rel.file_name()) {
                    return Ok((cloned, name.to_os_string()));
                }
            }
        }
        let root = self
            .root_fd(rel)?
            .try_clone()
            .map_err(|error| sync_io_error(rel, "cannot open source root", &error))?;
        let (fd, name) = open_rel_parent_and_name(&root, rel)?;
        if let Ok(cloned) = fd.try_clone() {
            self.dir_cache = Some((parent.to_path_buf(), cloned));
        }
        Ok((fd, name))
    }
}

struct LocalInput {
    file: File,
    dev: u64,
    ino: u64,
    size: u64,
    modified: Option<SystemTime>,
    rel: PathBuf,
}

impl SourceInput for LocalInput {
    fn read_chunk(&mut self, buffer: &mut [u8]) -> Result<usize, SyncError> {
        self.file
            .read(buffer)
            .map_err(|error| SyncError::at(&self.rel, format!("cannot read source file: {error}")))
    }
    fn finish(&mut self, observed: &Observed) -> Result<(), SyncError> {
        let current = self.file.metadata().map_err(|error| {
            SyncError::at(&self.rel, format!("cannot re-inspect source file: {error}"))
        })?;
        if current.dev() != self.dev
            || current.ino() != self.ino
            || current.len() != self.size
            || current.modified().ok() != self.modified
        {
            return Err(SyncError::at(&self.rel, "source file changed during read"));
        }
        if let Some(expected) = observed.identity {
            if metadata_identity(&current) != expected {
                return Err(SyncError::at(
                    &self.rel,
                    "source file identity changed during read",
                ));
            }
        }
        Ok(())
    }
}

impl SourceAccess for LocalAccess {
    fn list_dir(&mut self, rel: &Path) -> Result<Vec<Observed>, SyncError> {
        self.listing(rel, &AtomicBool::new(false))?.collect()
    }
    fn listing(&mut self, rel: &Path, cancelled: &AtomicBool) -> Result<Listing, SyncError> {
        let root = self.root_fd(rel)?;
        let dir = open_rel_dir(root, rel)?;
        if let Ok(cloned) = dir.try_clone() {
            self.dir_cache = Some((rel.to_path_buf(), cloned));
        }
        read_dir_fd(
            &dir,
            rel,
            self.preserve_xattrs,
            self.preserve_acls,
            cancelled,
        )
    }
    fn observe(&mut self, rel: &Path) -> Result<Option<Observed>, SyncError> {
        let dir = open_rel_dir(self.root_fd(rel)?, rel)?;
        observe_dir_fd(&dir, rel, self.preserve_xattrs, self.preserve_acls).map(Some)
    }
    fn observe_entry(&mut self, rel: &Path) -> Result<Option<Observed>, SyncError> {
        observe_entry_fd(
            self.root_fd(rel)?,
            rel,
            self.preserve_xattrs,
            self.preserve_acls,
        )
    }
    fn root_ignore_rules(&mut self, source_rel: &Path) -> Result<Vec<FilterRule>, SyncError> {
        let root = self.root_fd(source_rel)?;
        match read_ignore_at(root, source_rel)? {
            Some(data) => parse_ignore_rules(&data, &source_rel.join(".syignore")),
            None => Ok(Vec::new()),
        }
    }
    fn open_file(
        &mut self,
        rel: &Path,
        _observed: &Observed,
    ) -> Result<Box<dyn SourceInput>, SyncError> {
        let (parent, name) = self.parent_fd(rel)?;
        let file = open_at(
            &parent,
            &name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
        .map_err(|error| sync_io_error(rel, "cannot open source file", &error))?;
        let meta = file
            .metadata()
            .map_err(|error| SyncError::at(rel, format!("cannot inspect source file: {error}")))?;
        Ok(Box::new(LocalInput {
            file,
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            modified: meta.modified().ok(),
            rel: rel.to_path_buf(),
        }))
    }
    fn remove_source_file(
        &mut self,
        rel: &Path,
        expected: &SourceStamp,
        digest: [u8; 32],
    ) -> Result<(), SyncError> {
        remove_rel_entry(self.root_fd(rel)?, rel, expected, digest)
    }
    fn read_link(&mut self, rel: &Path) -> Result<PathBuf, SyncError> {
        let (parent, name) = self.parent_fd(rel)?;
        read_link_at(&parent, &name, rel)
    }
}

/// Local-to-local sync. With `contents`, children of `source` land
/// in `destination`; otherwise `destination` gains a child named
/// after `source`'s final component.
pub fn sync(source: &Path, destination: &Path, contents: bool, options: Options) -> Outcome {
    let root_destination = if contents {
        destination.to_path_buf()
    } else if let Some(name) = source.file_name() {
        destination.join(name)
    } else {
        return error_outcome(SyncError::at(source, "source has no final component"));
    };
    let source_meta = match fs::symlink_metadata(source) {
        Ok(meta) => meta,
        Err(error) => {
            return error_outcome(sync_io_error(source, "cannot inspect source root", &error))
        }
    };
    if source_meta.file_type().is_symlink() {
        return error_outcome(SyncError::at(source, "source root is a symlink"));
    }
    if !source_meta.is_dir() {
        return error_outcome(SyncError::at(source, "source root is not a directory"));
    }
    if let Err(error) = ensure_no_overlap(source, &root_destination, &root_destination, &options) {
        return error_outcome(error);
    }
    let mut access = LocalAccess::with_acls(source, options.preserve_xattrs, options.preserve_acls);
    run_with_source(&mut access, &root_destination, None, options)
}

/// Run the destination engine against a remote source. The
/// destination root is local to this process; `root_observed` is
/// `Some` only when the caller knows the source root metadata.
pub fn run_remote(
    access: &mut dyn SourceAccess,
    dest_root: &Path,
    root_observed: Option<Observed>,
    options: Options,
) -> Outcome {
    run_with_source(access, dest_root, root_observed, options)
}

fn run_with_source(
    access: &mut dyn SourceAccess,
    dest_root: &Path,
    root_observed: Option<Observed>,
    options: Options,
) -> Outcome {
    run_with_source_at(access, dest_root, Path::new(""), root_observed, options)
}

fn run_with_source_at(
    access: &mut dyn SourceAccess,
    dest_root: &Path,
    rel: &Path,
    root_observed: Option<Observed>,
    options: Options,
) -> Outcome {
    let root_observed = match root_observed {
        Some(observed) => Some(observed),
        None => match access.observe(rel) {
            Ok(observed) => observed,
            Err(error) => return error_outcome(error),
        },
    };
    let ignore_rules = match access.root_ignore_rules(rel) {
        Ok(rules) => rules,
        Err(error) => return error_outcome(error),
    };
    let mut options = options;
    options.rules.extend(ignore_rules);
    if options.rules.is_empty() && !(options.delete && options.max_delete.is_some()) {
        access.enable_directory_readahead();
    }
    let mut engine = Engine::new(access, options, dest_root, rel);
    if engine.options.delete {
        if let Some(max) = engine.options.max_delete {
            // Count through the held root FD when the destination
            // already exists as a directory. A missing root has
            // nothing to delete; a symlink/non-directory root is
            // rejected by ensure_dest_root below, so counting must
            // not follow it first.
            let should_count = match fs::symlink_metadata(dest_root) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                    if !engine.hold_dest_root(dest_root) {
                        return engine.outcome();
                    }
                    true
                }
                Ok(_) => false,
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => {
                    engine.fail_io(dest_root, "cannot inspect destination root", &error);
                    return engine.outcome();
                }
            };
            if should_count {
                match engine.count_deletable(rel, dest_root, true) {
                    Ok((count, _)) if count > max => {
                        engine.fail(dest_root, "maximum number of deletions exceeded");
                        return engine.outcome();
                    }
                    Ok(_) => {}
                    Err(error) => {
                        engine.fail_error(error);
                        return engine.outcome();
                    }
                }
            }
        }
    }
    if !engine.ensure_dest_root(dest_root) {
        return engine.outcome();
    }
    if !engine.hold_dest_root(dest_root) {
        return engine.outcome();
    }
    let dest_root_observed = fs::symlink_metadata(dest_root)
        .map(|meta| Observed::from_metadata(OsString::new(), &meta))
        .ok();
    let dest_root_created = engine.dest_root_created;
    engine.process_directory(
        rel,
        dest_root,
        root_observed.as_ref(),
        DirectoryAccess {
            identity: dest_root_observed.and_then(|entry| entry.identity),
            created: dest_root_created,
            restore_mode: None,
        },
        None,
    );
    engine.finish()
}

/// Synchronize one named source entry (file or symlink) found at
/// the root of `access` into local `dest_root`, optionally under a
/// different destination name.
pub fn run_single_file(
    access: &mut dyn SourceAccess,
    dest_root: &Path,
    file_name: &OsStr,
    dest_name: Option<&OsStr>,
    options: Options,
) -> Outcome {
    let rel = Path::new(file_name);
    let source_obs = match access.observe_entry(rel) {
        Ok(Some(observed)) => observed,
        Ok(None) => return error_outcome(SyncError::at(rel, "source entry not found")),
        Err(error) => return error_outcome(error),
    };
    run_single_file_with_obs(access, dest_root, file_name, dest_name, source_obs, options)
}

pub(crate) fn run_single_file_with_obs(
    access: &mut dyn SourceAccess,
    dest_root: &Path,
    file_name: &OsStr,
    dest_name: Option<&OsStr>,
    source_obs: Observed,
    options: Options,
) -> Outcome {
    let mut engine = Engine::new(access, options, dest_root, Path::new(""));
    if !engine.ensure_dest_root(dest_root) {
        return engine.outcome();
    }
    if !engine.hold_dest_root(dest_root) {
        return engine.outcome();
    }
    let rel = Path::new(file_name);
    if engine.excluded(rel, false) {
        engine.stats.files_skipped = engine.stats.files_skipped.saturating_add(1);
        return engine.outcome();
    }
    let dest_rel = PathBuf::from(dest_name.unwrap_or(file_name));
    let dest_path = dest_root.join(&dest_rel);
    let dest_obs = match engine.observe_destination(&dest_rel) {
        Ok(observed) => observed,
        Err(error) => return error_outcome(error),
    };
    match source_obs.kind {
        Kind::File => {
            engine.handle_file(rel, &dest_path, &source_obs, dest_obs.as_ref());
        }
        Kind::Symlink => {
            engine.handle_symlink(rel, &dest_path, &source_obs, dest_obs.as_ref());
        }
        Kind::Directory => {
            engine.fail(rel, "source entry is a directory");
        }
        Kind::Special => {
            engine.fail(rel, "special file entries are not supported by this build");
        }
    }
    engine.finish()
}

fn error_outcome(error: SyncError) -> Outcome {
    Outcome {
        stats: Stats::default(),
        error: Some(error),
    }
}

/// Local single-file sync: copy `source` (a file or symlink) into
/// directory `dest_dir`, under `dest_name` when given.
pub fn sync_file(
    source: &Path,
    dest_dir: &Path,
    dest_name: Option<&OsStr>,
    options: Options,
) -> Outcome {
    let Some(file_name) = source.file_name() else {
        return error_outcome(SyncError::at(source, "source has no final component"));
    };
    let parent = parent_or_current(source);
    let target_name = dest_name.unwrap_or(file_name);
    let target = normalize_directory_argument(dest_dir).join(target_name);
    if let Err(error) = ensure_no_overlap(
        source,
        &target,
        &normalize_directory_argument(dest_dir),
        &options,
    ) {
        return error_outcome(error);
    }
    let mut access = LocalAccess::with_acls(parent, options.preserve_xattrs, options.preserve_acls);
    run_single_file(&mut access, dest_dir, file_name, dest_name, options)
}

/// Local multi-source sync: each directory source follows its own
/// trailing-slash `contents` flag; each file/symlink source lands
/// in `dest` (as the destination file itself when it is the only
/// source and `dest` is not an existing directory).
pub fn sync_many(
    sources: &[PathBuf],
    contents: &[bool],
    dest: &Path,
    options: &Options,
) -> Outcome {
    if sources.len() == 1 {
        let source = &sources[0];
        let contents = contents.first().copied().unwrap_or(false);
        let meta = fs::symlink_metadata(source);
        let is_dir = meta
            .as_ref()
            .map(|meta| meta.is_dir() && !meta.file_type().is_symlink())
            .unwrap_or(false);
        if is_dir {
            return sync(source, dest, contents, options.clone());
        }
        let dest_name = single_file_dest_name(dest, true);
        let (dest_dir, dest_name) = match &dest_name {
            Some(name) => (parent_or_current(dest), Some(name.as_os_str())),
            None => (dest, None),
        };
        return sync_file(source, dest_dir, dest_name, options.clone());
    }

    let mut mounts = Vec::with_capacity(sources.len());
    for (index, source) in sources.iter().enumerate() {
        let meta = match fs::symlink_metadata(source) {
            Ok(meta) => meta,
            Err(error) => {
                return error_outcome(SyncError::at(
                    source,
                    format!("cannot inspect source root: {error}"),
                ));
            }
        };
        let is_dir = meta.is_dir() && !meta.file_type().is_symlink();
        if is_dir {
            let contents = contents.get(index).copied().unwrap_or(false);
            let named = if contents {
                None
            } else {
                let Some(name) = source.file_name().map(OsStr::to_os_string) else {
                    return error_outcome(SyncError::at(source, "source has no final component"));
                };
                Some(name)
            };
            let target = match &named {
                Some(name) => dest.join(name),
                None => dest.to_path_buf(),
            };
            if let Err(error) = ensure_no_overlap(source, &target, dest, options) {
                return error_outcome(error);
            }
            let mut access =
                LocalAccess::with_acls(source, options.preserve_xattrs, options.preserve_acls);
            let mut root_entry = match access.observe(Path::new("")) {
                Ok(Some(observed)) => observed,
                Ok(None) => {
                    return error_outcome(SyncError::at(source, "source root is not readable"))
                }
                Err(error) => return error_outcome(error),
            };
            match named {
                None => mounts.push(SourceMount {
                    access,
                    kind: MountKind::Contents,
                    root_entry: Some(root_entry),
                }),
                Some(name) => {
                    root_entry.name = name.clone();
                    mounts.push(SourceMount {
                        access,
                        kind: MountKind::Named(name),
                        root_entry: Some(root_entry),
                    });
                }
            }
        } else {
            let Some(file_name) = source.file_name().map(OsStr::to_os_string) else {
                return error_outcome(SyncError::at(source, "source has no final component"));
            };
            let parent = parent_or_current(source);
            let target = dest.join(&file_name);
            if let Err(error) = ensure_no_overlap(source, &target, dest, options) {
                return error_outcome(error);
            }
            let mut access =
                LocalAccess::with_acls(parent, options.preserve_xattrs, options.preserve_acls);
            let entries = match access.list_dir(Path::new("")) {
                Ok(entries) => entries,
                Err(error) => return error_outcome(error),
            };
            let Some(mut root_entry) = entries.into_iter().find(|entry| entry.name == file_name)
            else {
                return error_outcome(SyncError::at(source, "source entry not found"));
            };
            root_entry.name = file_name.clone();
            mounts.push(SourceMount {
                access,
                kind: MountKind::Leaf(file_name),
                root_entry: Some(root_entry),
            });
        }
    }
    let mut composite = CompositeAccess {
        mounts,
        dir_mounts: HashMap::new(),
        routes: HashMap::new(),
    };
    if let Err(error) = composite.list_dir(Path::new("")) {
        return error_outcome(error);
    }
    run_remote(&mut composite, dest, None, options.clone())
}

#[derive(Clone)]
enum MountKind {
    Contents,
    Named(OsString),
    Leaf(OsString),
}

struct SourceMount {
    access: LocalAccess,
    kind: MountKind,
    root_entry: Option<Observed>,
}

struct CompositeAccess {
    mounts: Vec<SourceMount>,
    dir_mounts: HashMap<PathBuf, Vec<usize>>,
    routes: HashMap<PathBuf, usize>,
}

fn mount_underlying_rel(kind: &MountKind, rel: &Path) -> Option<PathBuf> {
    match kind {
        MountKind::Contents => Some(rel.to_path_buf()),
        MountKind::Named(name) => {
            if rel.as_os_str().is_empty() {
                None
            } else if rel == Path::new(name) {
                Some(PathBuf::new())
            } else {
                rel.strip_prefix(name).ok().map(Path::to_path_buf)
            }
        }
        MountKind::Leaf(name) => {
            if rel == Path::new(name) {
                Some(PathBuf::from(name))
            } else {
                None
            }
        }
    }
}

impl CompositeAccess {
    fn clear_directory_children(&mut self, rel: &Path) {
        self.routes
            .retain(|path, _| path.parent().unwrap_or(Path::new("")) != rel);
        self.dir_mounts
            .retain(|path, _| path.parent().unwrap_or(Path::new("")) != rel);
    }

    fn merge_entries(
        &mut self,
        parent: &Path,
        mount_index: usize,
        entries: Vec<Observed>,
        merged: &mut HashMap<OsString, Observed>,
    ) -> Result<(), SyncError> {
        for entry in entries {
            let child_rel = parent.join(&entry.name);
            if let Some(existing) = merged.get(&entry.name) {
                if existing.kind == Kind::Directory && entry.kind == Kind::Directory {
                    merged.insert(entry.name.clone(), entry);
                    let members = self.dir_mounts.entry(child_rel).or_default();
                    if !members.contains(&mount_index) {
                        members.push(mount_index);
                    }
                    continue;
                }
                return Err(SyncError::at(
                    &child_rel,
                    "multiple sources provide different entries for the same path",
                ));
            }
            if entry.kind == Kind::Directory {
                self.dir_mounts.insert(child_rel, vec![mount_index]);
            } else {
                self.routes.insert(child_rel, mount_index);
            }
            merged.insert(entry.name.clone(), entry);
        }
        Ok(())
    }
}

impl SourceAccess for CompositeAccess {
    fn list_dir(&mut self, rel: &Path) -> Result<Vec<Observed>, SyncError> {
        validate_rel(rel)?;
        self.clear_directory_children(rel);
        let mut merged: HashMap<OsString, Observed> = HashMap::new();
        if rel.as_os_str().is_empty() {
            for index in 0..self.mounts.len() {
                let kind = self.mounts[index].kind.clone();
                match kind {
                    MountKind::Contents => {
                        let entries = self.mounts[index].access.list_dir(Path::new(""))?;
                        self.merge_entries(rel, index, entries, &mut merged)?;
                    }
                    MountKind::Named(name) => {
                        let Some(mut entry) = self.mounts[index].root_entry.clone() else {
                            continue;
                        };
                        entry.name = name;
                        self.merge_entries(rel, index, vec![entry], &mut merged)?;
                    }
                    MountKind::Leaf(name) => {
                        let Some(mut entry) = self.mounts[index].root_entry.clone() else {
                            continue;
                        };
                        entry.name = name;
                        self.merge_entries(rel, index, vec![entry], &mut merged)?;
                    }
                }
            }
        } else {
            let Some(members) = self.dir_mounts.get(rel).cloned() else {
                return Err(SyncError::at(rel, "source directory not found"));
            };
            for index in members {
                let kind = self.mounts[index].kind.clone();
                let Some(underlying) = mount_underlying_rel(&kind, rel) else {
                    continue;
                };
                let entries = self.mounts[index].access.list_dir(&underlying)?;
                self.merge_entries(rel, index, entries, &mut merged)?;
            }
        }
        let mut entries: Vec<Observed> = merged.into_values().collect();
        entries.sort_by(|left, right| left.name.as_bytes().cmp(right.name.as_bytes()));
        Ok(entries)
    }

    fn observe(&mut self, rel: &Path) -> Result<Option<Observed>, SyncError> {
        if !rel.as_os_str().is_empty() {
            return Ok(None);
        }
        for mount in self.mounts.iter().rev() {
            if matches!(mount.kind, MountKind::Contents) {
                return Ok(mount.root_entry.clone());
            }
        }
        Ok(None)
    }

    fn root_ignore_rules(&mut self, _source_rel: &Path) -> Result<Vec<FilterRule>, SyncError> {
        let mut rules = Vec::new();
        for mount in self.mounts.iter_mut() {
            let scope = match &mount.kind {
                MountKind::Contents => PathBuf::new(),
                MountKind::Named(name) => PathBuf::from(name),
                MountKind::Leaf(_) => continue,
            };
            for mut rule in mount.access.root_ignore_rules(Path::new(""))? {
                rule.scope = scope.clone();
                rules.push(rule);
            }
        }
        Ok(rules)
    }

    fn open_file(
        &mut self,
        rel: &Path,
        observed: &Observed,
    ) -> Result<Box<dyn SourceInput>, SyncError> {
        let index = *self
            .routes
            .get(rel)
            .ok_or_else(|| SyncError::at(rel, "source entry not found"))?;
        let kind = self.mounts[index].kind.clone();
        let underlying = mount_underlying_rel(&kind, rel)
            .ok_or_else(|| SyncError::at(rel, "source entry not found"))?;
        self.mounts[index].access.open_file(&underlying, observed)
    }

    fn read_link(&mut self, rel: &Path) -> Result<PathBuf, SyncError> {
        let index = *self
            .routes
            .get(rel)
            .ok_or_else(|| SyncError::at(rel, "source entry not found"))?;
        let kind = self.mounts[index].kind.clone();
        let underlying = mount_underlying_rel(&kind, rel)
            .ok_or_else(|| SyncError::at(rel, "source entry not found"))?;
        self.mounts[index].access.read_link(&underlying)
    }

    fn remove_source_file(
        &mut self,
        rel: &Path,
        expected: &SourceStamp,
        digest: [u8; 32],
    ) -> Result<(), SyncError> {
        let index = *self
            .routes
            .get(rel)
            .ok_or_else(|| SyncError::at(rel, "source entry not found"))?;
        let kind = self.mounts[index].kind.clone();
        let underlying = mount_underlying_rel(&kind, rel)
            .ok_or_else(|| SyncError::at(rel, "source entry not found"))?;
        self.mounts[index]
            .access
            .remove_source_file(&underlying, expected, digest)
    }
}

fn single_file_dest_name(dest: &Path, sole_source: bool) -> Option<OsString> {
    if !sole_source {
        return None;
    }
    if dest.as_os_str().as_bytes().ends_with(b"/") {
        return None;
    }
    match fs::symlink_metadata(dest) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => None,
        _ => dest.file_name().map(|name| name.to_os_string()),
    }
}

// Removing children changes a directory's size and mtime by design.
// For leaves, an edit in place must invalidate the observation too.
#[derive(PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct DestinationStamp {
    identity: FileIdentity,
    kind: Kind,
    version: Option<(u64, i64, u32)>,
}

impl DestinationStamp {
    fn capture(entry: &Observed) -> Option<Self> {
        Some(Self {
            identity: entry.identity?,
            kind: entry.kind,
            version: (entry.kind != Kind::Directory).then_some((
                entry.size,
                entry.modified_seconds,
                entry.modified_nanoseconds,
            )),
        })
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingDelete {
    rel: OsString,
    expected: DestinationStamp,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingRemoval {
    source: OsString,
    dest: OsString,
    source_stamp: SourceStamp,
    published: DestinationStamp,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PendingDirectory {
    rel: OsString,
    source: Option<Observed>,
    access: DirectoryAccess,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct DirectoryAccess {
    identity: Option<FileIdentity>,
    created: bool,
    restore_mode: Option<u32>,
}

struct Siblings<'a> {
    parent: &'a Path,
    sources: &'a [Observed],
    destinations: &'a [Observed],
}

struct Engine<'a> {
    access: &'a mut dyn SourceAccess,
    options: Options,
    stats: Stats,
    error: Option<SyncError>,
    cleanup_reported: bool,
    stage_counter: AtomicU64,
    hardlinks: HashMap<FileIdentity, PathBuf>,
    backed_up_targets: HashSet<PathBuf>,
    reserved_backups: HashSet<PathBuf>,
    dest_dir_stack: Vec<(PathBuf, File)>,
    scratch: Vec<u8>,
    removals: Deferred<PendingRemoval>,
    deletes: Deferred<PendingDelete>,
    finalizers: Deferred<PendingDirectory>,
    source_listings: HashMap<PathBuf, Listing>,
    dest_listings: HashMap<PathBuf, Listing>,
    cached_bytes: usize,
    dest_root: PathBuf,
    dest_root_fd: Option<File>,
    filesystem: Filesystem,
    root_device: Option<u64>,
    name_order: NameOrder,
    dest_root_created: bool,
    umask: u32,
    root_rel: PathBuf,
}

impl<'a> Engine<'a> {
    fn new(
        access: &'a mut dyn SourceAccess,
        options: Options,
        dest_root: &Path,
        rel: &Path,
    ) -> Self {
        Engine {
            access,
            options,
            stats: Stats::default(),
            error: None,
            cleanup_reported: false,
            stage_counter: AtomicU64::new(0),
            hardlinks: HashMap::new(),
            backed_up_targets: HashSet::new(),
            reserved_backups: HashSet::new(),
            dest_dir_stack: Vec::new(),
            scratch: Vec::new(),
            removals: Deferred::new(),
            deletes: Deferred::new(),
            finalizers: Deferred::new(),
            source_listings: HashMap::new(),
            dest_listings: HashMap::new(),
            cached_bytes: 0,
            dest_root: dest_root.to_path_buf(),
            dest_root_fd: None,
            filesystem: Filesystem::Other,
            root_device: None,
            name_order: NameOrder::Raw,
            dest_root_created: false,
            umask: current_umask(),
            root_rel: rel.to_path_buf(),
        }
    }

    fn queue_removal(&mut self, rel: &Path, dest: &Path, source: &Observed) -> bool {
        if !self.options.remove_source_files {
            return true;
        }
        let Some(stamp) = SourceStamp::capture(source) else {
            return self.fail(rel, "missing source identity for removal");
        };
        let published = match self.current_destination_stamp(dest) {
            Ok(Some(entry)) if entry.kind == source.kind => entry,
            Ok(_) => return self.fail(dest, "destination changed after publication"),
            Err(error) => return self.fail_error(error),
        };
        match self.removals.push(PendingRemoval {
            source: rel.into(),
            dest: dest.into(),
            source_stamp: stamp,
            published,
        }) {
            Ok(()) => true,
            Err(error) => self.fail_error(error),
        }
    }

    fn finish_removals(&mut self) -> Result<(), SyncError> {
        for item in self.removals.drain() {
            let item = item?;
            let source = PathBuf::from(item.source);
            let dest = PathBuf::from(item.dest);
            let stamp = item.source_stamp;
            // Resolve from the operand again: a pinned directory can still
            // contain the published file after its name has been replaced.
            let check = || {
                let root = open_root_fd(&self.dest_root)
                    .map_err(|e| sync_io_error(&dest, "cannot reopen destination root", &e))?;
                let (parent, name) = open_rel_parent_and_name(&root, &dest)?;
                let entry = observed_from_stat(OsString::new(), &stat_at(&parent, &name, &dest)?);
                if DestinationStamp::capture(&entry).as_ref() != Some(&item.published) {
                    return Err(SyncError::at(
                        &dest,
                        "destination changed before source removal",
                    ));
                }
                Ok((parent, name))
            };
            let (parent, name) = check()?;
            let digest = removal_digest(&parent, &name, &dest, stamp.symlink)?;
            check()?;
            if self.options.cancelled.load(Ordering::Acquire) {
                return Err(SyncError::at(&source, "cancelled"));
            }
            self.access.remove_source_file(&source, &stamp, digest)?;
            self.stats.sources_removed = self.stats.sources_removed.saturating_add(1);
        }
        Ok(())
    }

    fn restore_directory(&mut self, rel: &Path, identity: Option<FileIdentity>, mode: u32) {
        let restore = || {
            let dir = self
                .dest_dir_fd(rel)
                .ok_or_else(|| SyncError::at(rel, "cannot reopen directory"))?;
            let meta = dir
                .metadata()
                .map_err(|e| sync_io_error(rel, "cannot inspect directory", &e))?;
            if Some(metadata_identity(&meta)) != identity {
                return Err(SyncError::at(rel, "directory changed during sync"));
            }
            fchmod_fd(&dir, mode, rel)
        };
        if let Err(error) = restore() {
            self.cleanup_failure(error);
        }
    }

    fn cleanup_failure(&mut self, error: SyncError) {
        if let Some(primary) = &mut self.error {
            if !self.cleanup_reported {
                self.cleanup_reported = true;
                primary
                    .message
                    .push_str(&format!("; directory cleanup failed: {error}"));
            }
        } else {
            self.fail_error(error);
        }
    }

    fn finish(mut self) -> Outcome {
        // Even on cancellation, read the postorder list to undo temporary
        // access. Never apply source metadata or start deletions on failure.
        let prepared = self.finalizers.prepare(&AtomicBool::new(false));
        if self.error.is_none() && prepared.is_ok() {
            let cancelled = &self.options.cancelled;
            self.error = self
                .deletes
                .prepare(cancelled)
                .and_then(|()| self.removals.prepare(cancelled))
                .and_then(|()| self.finish_deletes())
                .err();
        }
        if let Err(error) = prepared {
            self.cleanup_failure(error);
        } else {
            for item in self.finalizers.drain() {
                let dir = match item {
                    Ok(dir) => dir,
                    Err(error) => {
                        self.cleanup_failure(error);
                        break;
                    }
                };
                let rel = Path::new(&dir.rel);
                if self.error.is_none() && self.check_cancelled(rel) {
                    self.finalize_directory(
                        rel,
                        dir.source.as_ref(),
                        dir.access.identity,
                        dir.access.created,
                    );
                }
                if self.error.is_some() {
                    if let Some(mode) = dir.access.restore_mode {
                        self.restore_directory(rel, dir.access.identity, mode);
                    }
                }
            }
        }
        if self.error.is_none() {
            self.error = self.finish_removals().err();
        }
        self.outcome()
    }

    fn outcome(self) -> Outcome {
        Outcome {
            stats: self.stats,
            error: self.error,
        }
    }
    fn fail(&mut self, path: &Path, message: impl Into<String>) -> bool {
        if self.error.is_none() {
            self.error = Some(SyncError::at(path, message));
        }
        false
    }
    fn fail_io(&mut self, path: &Path, context: &str, error: &io::Error) -> bool {
        self.fail(path, format!("{context}: {error}"))
    }
    fn fail_error(&mut self, error: SyncError) -> bool {
        if self.error.is_none() {
            self.error = Some(error);
        }
        false
    }
    fn check_cancelled(&mut self, path: &Path) -> bool {
        if self.options.cancelled.load(Ordering::Acquire) {
            self.fail(path, "cancelled")
        } else {
            true
        }
    }
    fn ensure_dest_root(&mut self, dest_root: &Path) -> bool {
        if dest_root.as_os_str().is_empty() {
            return self.fail(dest_root, "destination directory is empty");
        }
        match fs::symlink_metadata(dest_root) {
            Ok(meta) if meta.file_type().is_symlink() => self.fail(
                dest_root,
                "destination root is a symlink; refusing to follow it",
            ),
            Ok(meta) if !meta.is_dir() => {
                self.fail(dest_root, "destination root exists and is not a directory")
            }
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !self.options.dry_run {
                    if let Err(error) = fs::create_dir_all(dest_root) {
                        return self.fail_io(dest_root, "cannot create destination root", &error);
                    }
                }
                self.dest_root_created = true;
                self.stats.dirs_created = self.stats.dirs_created.saturating_add(1);
                true
            }
            Err(error) => self.fail_io(dest_root, "cannot inspect destination root", &error),
        }
    }
    fn hold_dest_root(&mut self, dest_root: &Path) -> bool {
        match open_root_fd(dest_root) {
            Ok(root) => {
                self.filesystem = Filesystem::detect(&root);
                self.name_order = self.filesystem.name_order(&root);
                self.root_device = root.metadata().ok().map(|m| m.dev());
                self.dest_root_fd = Some(root);
                true
            }
            Err(error) => {
                if self.options.dry_run && self.dest_root_created {
                    self.dest_root_fd = None;
                    true
                } else {
                    self.fail_io(dest_root, "cannot open destination root", &error)
                }
            }
        }
    }

    fn dest_dir_fd(&self, rel: &Path) -> Option<File> {
        if let Some((_, fd)) = self
            .dest_dir_stack
            .iter()
            .rev()
            .find(|(path, _)| path == rel)
        {
            if let Ok(cloned) = fd.try_clone() {
                return Some(cloned);
            }
        }
        let root = self.dest_root_fd.as_ref()?;
        open_rel_dir(root, rel).ok()
    }

    fn dest_fd_for(&self, rel: &Path) -> Option<File> {
        if rel == self.root_rel {
            return self
                .dest_root_fd
                .as_ref()
                .and_then(|fd| fd.try_clone().ok());
        }
        if let Some(parent) = rel.parent() {
            if let Some((_, parent_fd)) = self
                .dest_dir_stack
                .iter()
                .rev()
                .find(|(path, _)| path == parent)
            {
                if let Some(name) = rel.file_name() {
                    if let Ok(fd) = open_at(
                        parent_fd,
                        name,
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    ) {
                        return Some(fd);
                    }
                }
            }
        }
        self.dest_dir_fd(rel)
    }

    fn dest_parent_fd(&self, rel: &Path) -> Option<(File, OsString)> {
        let name = rel.file_name()?.to_os_string();
        let parent = rel.parent().unwrap_or(Path::new(""));
        Some((self.dest_dir_fd(parent)?, name))
    }

    fn observe_destination(&self, dest_rel: &Path) -> Result<Option<Observed>, SyncError> {
        let Some(root) = self.dest_root_fd.as_ref() else {
            return Ok(None);
        };
        let (parent, name) = open_rel_parent_and_name(root, dest_rel)?;
        let stat = match stat_no_follow(&parent, &c_string(&name, dest_rel)?) {
            Ok(stat) => stat,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(sync_io_error(
                    dest_rel,
                    "cannot inspect destination entry",
                    &e,
                ))
            }
        };
        let mut observed = observed_from_stat(name.clone(), &stat);
        #[cfg(target_os = "macos")]
        {
            if observed.name.as_bytes().starts_with(b"._") && self.filesystem.fat_family() {
                if filesystem::apple_double(&parent, &observed) {
                    return Err(SyncError::at(
                        dest_rel,
                        "destination is a managed AppleDouble sidecar",
                    ));
                }
                return Ok(Some(observed));
            }
            if self.options.preserve_xattrs {
                read_link_attrs(&parent, &mut observed, dest_rel)?;
            }
        }
        if (self.options.preserve_xattrs || self.options.preserve_acls)
            && matches!(observed.kind, Kind::File | Kind::Directory)
        {
            let file = open_at(
                &parent,
                &name,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
            .map_err(|error| sync_io_error(dest_rel, "cannot open destination entry", &error))?;
            observed.xattrs = read_xattrs_and_acls_fd(
                &file,
                self.options.preserve_xattrs,
                self.options.preserve_acls,
                dest_rel,
            )?;
        }
        Ok(Some(observed))
    }

    // Retain small preflight listings by moving, not cloning, them. Cache
    // both sides together or neither; a miss re-lists on the execution pass.
    fn cache_preflight(
        &mut self,
        rel: &Path,
        mut source: Option<Listing>,
        mut dest: Listing,
    ) -> Result<(), SyncError> {
        const BUDGET: usize = 8 * 1024 * 1024;
        if self.options.preserve_xattrs || self.options.preserve_acls || self.cached_bytes >= BUDGET
        {
            return Ok(());
        }
        let cost = |listing: &Listing| {
            // A rewound spill retains one descriptor. Charge a quarter
            // of the cache so preflight can never pin more than four.
            if listing.spilled() {
                return BUDGET / 4;
            }
            let entries = &listing.entries;
            128 + rel.as_os_str().len()
                + entries.capacity() * std::mem::size_of::<Observed>()
                + entries
                    .iter()
                    .map(|entry| entry.name.capacity())
                    .sum::<usize>()
        };
        let bytes = cost(&dest) + source.as_ref().map_or(0, cost);
        if bytes <= BUDGET - self.cached_bytes {
            if let Some(listing) = &mut source {
                listing.rewind()?;
            }
            dest.rewind()?;
            self.cached_bytes += bytes;
            if let Some(entries) = source {
                self.source_listings.insert(rel.to_path_buf(), entries);
            }
            self.dest_listings.insert(rel.to_path_buf(), dest);
        }
        Ok(())
    }

    fn take_dest_listing(&mut self, rel: &Path, dest_dir: &Path) -> Result<Listing, SyncError> {
        match self.dest_listings.remove(rel) {
            Some(entries) => Ok(entries),
            None => self.list_dest(rel, dest_dir),
        }
    }

    fn list_dest(&self, rel: &Path, dest_dir: &Path) -> Result<Listing, SyncError> {
        if let Some((_, fd)) = self
            .dest_dir_stack
            .iter()
            .rev()
            .find(|(path, _)| path == rel)
        {
            return match read_dir_fd(
                fd,
                rel,
                self.options.preserve_xattrs,
                self.options.preserve_acls,
                &self.options.cancelled,
            ) {
                Ok(entries) => Ok(entries),
                Err(error) => match fs::symlink_metadata(dest_dir) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        Ok(Listing::memory(Vec::new()))
                    }
                    _ => Err(error),
                },
            };
        }
        if let Some(root_fd) = &self.dest_root_fd {
            return match list_immediate_fd(
                root_fd,
                rel,
                self.options.preserve_xattrs,
                self.options.preserve_acls,
                &self.options.cancelled,
            ) {
                Ok(entries) => Ok(entries),
                Err(error) => match fs::symlink_metadata(dest_dir) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        Ok(Listing::memory(Vec::new()))
                    }
                    _ => Err(error),
                },
            };
        }
        list_local(dest_dir, rel).map(Listing::memory)
    }

    fn excluded(&self, rel: &Path, is_dir: bool) -> bool {
        let relative = rel.strip_prefix(&self.root_rel).unwrap_or(rel);
        for rule in &self.options.rules {
            let candidate = if rule.scope.as_os_str().is_empty() {
                relative
            } else {
                let Ok(rest) = relative.strip_prefix(&rule.scope) else {
                    continue;
                };
                if rest.as_os_str().is_empty() {
                    continue;
                }
                rest
            };
            if pattern_matches(&rule.pattern, candidate, is_dir) {
                return !rule.include;
            }
        }
        false
    }
}

impl<'a> Engine<'a> {
    fn process_directory(
        &mut self,
        rel: &Path,
        dest_dir: &Path,
        source_obs: Option<&Observed>,
        access: DirectoryAccess,
        siblings: Option<Siblings<'_>>,
    ) -> bool {
        // Leave half the 32-FD release budget for roots, source handles,
        // staging, listings and transport. Keep the active end of a deep
        // walk hot; evicted ancestors can be reopened relative to the root.
        const PINNED_DIRS: usize = 16;
        if let Some(fd) = self.dest_fd_for(rel) {
            if self.dest_dir_stack.len() == PINNED_DIRS {
                self.dest_dir_stack.remove(0);
            }
            self.dest_dir_stack.push((rel.to_path_buf(), fd));
        }
        let previous_deletes = self.deletes.len();
        let DirectoryAccess {
            identity,
            created: dest_created,
            restore_mode,
        } = access;
        // Backup conflicts are checked when planning a deletion, not when
        // draining it. Retain only the active directories' reservations.
        let parent_backups = std::mem::take(&mut self.reserved_backups);
        let mut result = self.process_directory_inner(rel, dest_dir, dest_created, siblings);
        self.reserved_backups = parent_backups;
        if self.deletes.len() == previous_deletes {
            if result {
                result = self.finalize_directory(rel, source_obs, identity, dest_created);
            }
            if !result {
                if let Some(mode) = restore_mode {
                    self.restore_directory(rel, identity, mode);
                }
            }
        } else if result || restore_mode.is_some() {
            // A failed ancestor must still be restored after deferred children.
            if let Err(error) = self.finalizers.push(PendingDirectory {
                rel: rel.into(),
                source: source_obs.cloned(),
                access,
            }) {
                self.cleanup_failure(error);
                result = false;
                if let Some(mode) = restore_mode {
                    self.restore_directory(rel, identity, mode);
                }
            }
        }
        if self
            .dest_dir_stack
            .last()
            .is_some_and(|(path, _)| path == rel)
        {
            self.dest_dir_stack.pop();
        }
        result
    }

    // Keep raw order for batching unless a name actually needs pairing.
    // Detect collisions even for an empty destination, before publishing files.
    fn needs_pairing(
        &self,
        sources: &[Observed],
        destinations: &[Observed],
    ) -> Result<bool, SyncError> {
        if self.name_order == NameOrder::Raw
            || sources
                .iter()
                .map(|s| &s.name)
                .eq(destinations.iter().map(|d| &d.name))
        {
            return Ok(false);
        }
        let mut names = HashMap::with_capacity(sources.len());
        for source in sources {
            if names
                .insert(self.name_order.key(&source.name), &source.name)
                .is_some()
            {
                return Err(SyncError::at(
                    Path::new(&source.name),
                    "names collide on destination filesystem",
                ));
            }
        }
        Ok(destinations.iter().any(|d| {
            names
                .get(&self.name_order.key(&d.name))
                .is_some_and(|name| **name != d.name)
        }))
    }

    // The wire always uses raw names. Re-sort both streams locally when
    // aliases can cross page boundaries; never retain a directory-sized map
    // for a spilled listing.
    fn prepare_merge(
        &self,
        sources: &mut Listing,
        destinations: &mut Listing,
    ) -> Result<NameOrder, SyncError> {
        if self.name_order == NameOrder::Raw
            || (!sources.spilled() && sources.entries.is_empty())
            || (!sources.spilled()
                && !destinations.spilled()
                && !self.needs_pairing(&sources.entries, &destinations.entries)?)
        {
            return Ok(NameOrder::Raw);
        }
        sources.sort_by_name(self.name_order, &self.options.cancelled)?;
        destinations.sort_by_name(self.name_order, &self.options.cancelled)?;
        Ok(self.name_order)
    }

    fn verify_alias(
        &self,
        rel: &Path,
        source: &Observed,
        dest: &Observed,
    ) -> Result<(), SyncError> {
        if source.name != dest.name {
            let child = rel.join(&source.name);
            self.verify_destination(&child, Some(dest), &child)?;
        }
        Ok(())
    }

    fn process_directory_inner(
        &mut self,
        rel: &Path,
        dest_dir: &Path,
        dest_created: bool,
        siblings: Option<Siblings<'_>>,
    ) -> bool {
        if !self.check_cancelled(rel) {
            return false;
        }
        let batch = !self.options.dry_run && self.access.batches_files();
        let mut sources = match self
            .source_listings
            .remove(rel)
            .map_or_else(|| self.access.listing(rel, &self.options.cancelled), Ok)
        {
            Ok(entries) => entries,
            Err(error) => return self.fail_error(error),
        };
        let mut destinations = match self.take_dest_listing(rel, dest_dir) {
            Ok(entries) => entries,
            Err(error) => return self.fail_error(error),
        };
        let order = match self.prepare_merge(&mut sources, &mut destinations) {
            Ok(value) => value,
            Err(error) => return self.fail_error(error),
        };
        let mut dest_only = Deferred::new();
        if self.options.backup {
            if let Err(error) = self.reserve_backup_names(rel, &mut sources) {
                return self.fail_error(error);
            }
        }
        // Existing leaves reuse their planning listing. Newly created leaves
        // must still be empty when reached, or queued replies may not match.
        if batch
            && dest_created
            && self.access.files_pending()
            && (destinations.spilled() || !destinations.entries.is_empty())
        {
            return self.fail(rel, "destination directory changed during sync");
        }
        let mut source_index = 0usize;
        let mut dest_index = 0usize;
        loop {
            if let Err(error) = sources
                .refill(&mut source_index)
                .and_then(|()| destinations.refill(&mut dest_index))
            {
                return self.fail_error(error);
            }
            let source_entries = &sources.entries;
            let dest_entries = &destinations.entries;
            if source_index == source_entries.len() && dest_index == dest_entries.len() {
                break;
            }
            if self.error.is_some() || !self.check_cancelled(rel) {
                break;
            }
            let source_entry = source_entries.get(source_index);
            let remaining_dest = &dest_entries[dest_index..];
            let dest_entry = remaining_dest.first();
            let cmp = match (source_entry, dest_entry) {
                (Some(source), Some(dest)) => order.compare(&source.name, &dest.name),
                (Some(_), None) => std::cmp::Ordering::Less,
                _ => std::cmp::Ordering::Greater,
            };
            let take_source = cmp.is_le();
            let take_dest = cmp.is_ge();
            if take_source {
                source_index += 1;
            }
            if take_dest {
                dest_index += 1;
            }
            let Some(source) = source_entry.filter(|_| take_source) else {
                if let Some(dest) = dest_entry.filter(|_| self.options.delete) {
                    if let Err(error) = dest_only.push(dest.clone()) {
                        return self.fail_error(error);
                    }
                }
                continue;
            };
            let dest = dest_entry.filter(|_| take_dest);
            let child_rel = rel.join(&source.name);
            if let Some(meta) = dest {
                if let Err(error) = self.verify_alias(rel, source, meta) {
                    return self.fail_error(error);
                }
            }
            if self.excluded(&child_rel, source.kind == Kind::Directory) {
                if self.options.delete_excluded {
                    if let Some(dest) = dest {
                        if let Err(error) = dest_only.push(dest.clone()) {
                            return self.fail_error(error);
                        }
                    }
                }
                continue;
            }
            let mut renamed_leaf = false;
            if let Some(meta) = dest.filter(|d| self.filesystem.needs_rename(&source.name, &d.name))
            {
                let old = &meta.name;
                if source.kind == meta.kind
                    && !self.options.ignore_existing
                    && !(source.kind == Kind::File
                        && self.file_action(source, dest) == FileAction::Skip)
                {
                    if !self.options.dry_run {
                        let old_rel = rel.join(old);
                        if let Err(error) = self
                            .verify_destination(&old_rel, dest, &old_rel)
                            .and_then(|()| self.verify_destination(&child_rel, dest, &child_rel))
                        {
                            return self.fail_error(error);
                        }
                        let Some(dir) = self.dest_dir_fd(rel) else {
                            return self.fail(rel, "cannot open destination directory");
                        };
                        if let Err(error) = renameat_fd(&dir, old, &dir, &source.name) {
                            return self.fail_io(&child_rel, "cannot update name spelling", &error);
                        }
                    }
                    renamed_leaf = source.kind != Kind::Directory;
                    if self.options.verbose {
                        println!(
                            "rename {} -> {}",
                            rel.join(old).display(),
                            child_rel.display()
                        );
                    }
                }
            }
            let can_cross =
                order == NameOrder::Raw && !destinations.spilled() && !sources.spilled();
            if batch
                && source.kind == Kind::File
                && !self.access.files_pending()
                && self.file_action(source, dest) == FileAction::Copy
            {
                let remaining_sources = &source_entries[source_index - 1..];
                // Do not predict absence beyond the destination window.
                let known = match remaining_dest.last() {
                    Some(last) if destinations.spilled() => remaining_sources
                        .partition_point(|s| order.compare(&s.name, &last.name).is_le()),
                    _ => remaining_sources.len(),
                };
                let files = self.file_batch(
                    rel,
                    &remaining_sources[..known],
                    remaining_dest,
                    siblings.as_ref().filter(|_| can_cross),
                    order,
                );
                if files.len() > 1 {
                    if let Err(error) = self.access.request_files(rel, files) {
                        return self.fail_error(error);
                    }
                }
            }
            let dest_path = dest_dir.join(&source.name);
            let skipped = self.stats.files_skipped;
            let handled = match source.kind {
                Kind::Directory => self.handle_directory(
                    &child_rel,
                    &dest_path,
                    source,
                    dest,
                    Siblings {
                        parent: rel,
                        sources: if can_cross {
                            &source_entries[source_index..]
                        } else {
                            &[]
                        },
                        destinations: &dest_entries[dest_index..],
                    },
                ),
                Kind::File => self.handle_file(&child_rel, &dest_path, source, dest),
                Kind::Symlink => self.handle_symlink(&child_rel, &dest_path, source, dest),
                Kind::Special => self.fail(
                    &child_rel,
                    "special file entries are not supported by this build",
                ),
            };
            if !handled {
                break;
            }
            if renamed_leaf && self.stats.files_skipped > skipped {
                self.stats.files_skipped = skipped;
                self.stats.files_updated = self.stats.files_updated.saturating_add(1);
            }
        }
        if self.error.is_some() {
            return false;
        }
        if self.options.delete {
            if let Err(error) = dest_only.prepare(&self.options.cancelled) {
                return self.fail_error(error);
            }
            for entry in dest_only.drain() {
                let entry: Observed = match entry {
                    Ok(e) => e,
                    Err(error) => return self.fail_error(error),
                };
                let child_rel = rel.join(&entry.name);
                let dest_path = dest_dir.join(&entry.name);
                if let Err(error) = self.plan_delete(&child_rel, &dest_path, &entry) {
                    return self.fail_error(error);
                }
            }
        }
        true
    }

    fn handle_directory(
        &mut self,
        rel: &Path,
        dest_path: &Path,
        source: &Observed,
        dest: Option<&Observed>,
        siblings: Siblings<'_>,
    ) -> bool {
        let mut created = false;
        let mut restore_mode = None;
        match dest {
            Some(meta) if meta.kind == Kind::Directory => {
                if !self.options.dry_run {
                    if let Err(error) = self.verify_destination(rel, Some(meta), rel) {
                        return self.fail_error(error);
                    }
                }
                if self.options.preserve_permissions
                    && !self.options.dry_run
                    && (meta.mode & 0o700) != 0o700
                {
                    let Some((parent_fd, name)) = self.dest_parent_fd(rel) else {
                        return self.fail(rel, "cannot open destination directory");
                    };
                    if let Err(error) =
                        fchmodat_fd(&parent_fd, &name, (meta.mode & 0o7777) | 0o700, rel)
                    {
                        return self.fail_error(error);
                    }
                    restore_mode = Some(meta.mode & 0o7777);
                }
            }
            Some(_) => {
                return self.fail(
                    rel,
                    "source directory would replace a non-directory destination entry",
                );
            }
            None => {
                created = true;
                self.stats.dirs_created = self.stats.dirs_created.saturating_add(1);
                if !self.options.dry_run {
                    let final_mode =
                        new_entry_mode(source.mode, self.options.preserve_permissions, self.umask);
                    let temp_mode = (final_mode & 0o777) | 0o700;
                    let Some((parent_fd, name)) = self.dest_parent_fd(rel) else {
                        return self.fail(rel, "cannot open destination directory");
                    };
                    let result = mkdirat_fd(&parent_fd, &name, temp_mode)
                        .map_err(|error| {
                            sync_io_error(rel, "cannot create destination directory", &error)
                        })
                        .and_then(|()| fchmodat_fd(&parent_fd, &name, temp_mode, rel));
                    if let Err(error) = result {
                        return self.fail_error(error);
                    }
                }
            }
        }
        self.process_directory(
            rel,
            dest_path,
            Some(source),
            DirectoryAccess {
                identity: dest.and_then(|entry| entry.identity),
                created,
                restore_mode,
            },
            Some(siblings),
        )
    }

    fn file_batch(
        &mut self,
        dir: &Path,
        sources: &[Observed],
        destinations: &[Observed],
        siblings: Option<&Siblings<'_>>,
        order: NameOrder,
    ) -> Vec<FileRequest> {
        let mut batch = FileBatch {
            files: Vec::new(),
            remaining: BATCH_BYTES,
            path_bytes: BATCH_PATH_BYTES,
        };
        if !self.extend_batch(&mut batch, dir, sources, destinations, order) {
            return batch.files;
        }
        let Some(siblings) = siblings else {
            return batch.files;
        };
        let mut dest = siblings.destinations.iter().peekable();
        // Bound retained destination listings independently of the source page.
        let mut slots = 4096;
        for (index, source) in siblings.sources.iter().enumerate() {
            if source.kind != Kind::Directory || self.options.cancelled.load(Ordering::Acquire) {
                break;
            }
            let rel = siblings.parent.join(&source.name);
            let Some(files) = self.access.prefetched_dir(index, &rel) else {
                break;
            };
            if files.iter().any(|file| file.kind != Kind::File) {
                break;
            }
            let listing = if let Some(entry) = matching_entry(&mut dest, source, NameOrder::Raw) {
                if entry.kind != Kind::Directory
                    || self.dest_listings.contains_key(&rel)
                    || self.options.preserve_xattrs
                    || self.options.preserve_acls
                {
                    break;
                }
                // Leave access failures to the normal walk, which can widen
                // permissions and must report errors in traversal order.
                let Some(fd) = self.dest_fd_for(&rel) else {
                    break;
                };
                let Ok(entries) = read_dir_fd(&fd, &rel, false, false, &self.options.cancelled)
                else {
                    break;
                };
                if entries.spilled() {
                    break;
                }
                let entries = entries.entries;
                if !matches!(self.needs_pairing(files, &entries), Ok(false)) {
                    break;
                }
                if entries.capacity() > slots {
                    break;
                }
                slots -= entries.capacity();
                Some(entries)
            } else {
                None
            };
            let complete = self.extend_batch(
                &mut batch,
                &rel,
                files,
                listing.as_deref().unwrap_or_default(),
                NameOrder::Raw,
            );
            // Execute against the same observations used for selection. The
            // walk still verifies each directory and each publication.
            if let Some(entries) = listing {
                self.dest_listings.insert(rel, Listing::memory(entries));
            }
            if !complete {
                break;
            }
        }
        batch.files
    }

    // Continue only across entries that cannot need another source RPC.
    fn extend_batch(
        &self,
        batch: &mut FileBatch,
        dir: &Path,
        sources: &[Observed],
        destinations: &[Observed],
        order: NameOrder,
    ) -> bool {
        let mut dest = destinations.iter().peekable();
        for source in sources {
            if source.kind != Kind::File || (self.options.preserve_hardlinks && source.nlink > 1) {
                return false;
            }
            if !self.options.rules.is_empty() && self.excluded(&dir.join(&source.name), false) {
                continue;
            }
            match self.file_action(source, matching_entry(&mut dest, source, order)) {
                FileAction::QuickMatch | FileAction::Skip => continue,
                FileAction::Copy
                    if source.size < DELTA_MIN_BYTES && source.size <= batch.remaining =>
                {
                    let path = dir.join(&source.name);
                    let len = path.as_os_str().len();
                    if len > batch.path_bytes {
                        return false;
                    }
                    batch.path_bytes -= len;
                    batch.files.push(FileRequest::new(path, source));
                    batch.remaining -= source.size;
                    if batch.files.len() == BATCH_FILES {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        true
    }

    fn times_match(&self, source: &Observed, dest: &Observed) -> bool {
        times_within(
            source,
            dest,
            self.options.modify_window_seconds,
            self.filesystem,
            self.root_device,
        )
    }

    fn file_action(&self, source: &Observed, dest: Option<&Observed>) -> FileAction {
        let Some(meta) = dest else {
            return if self.options.existing_only {
                FileAction::Skip
            } else {
                FileAction::Copy
            };
        };
        if self.options.ignore_existing {
            return FileAction::Skip;
        }
        if meta.kind != Kind::File {
            return FileAction::Conflict;
        }
        if self.options.update_only && meta.modified() > source.modified() {
            return FileAction::Skip;
        }
        if !self.options.ignore_times
            && meta.size == source.size
            && (self.options.size_only || self.times_match(source, meta))
        {
            FileAction::QuickMatch
        } else {
            FileAction::Copy
        }
    }

    fn preview_publication(&mut self, dest_rel: &Path, existed: bool) -> bool {
        if existed {
            if let Err(error) = self.check_backup_name(dest_rel) {
                return self.fail_error(error);
            }
            self.stats.files_updated = self.stats.files_updated.saturating_add(1);
        } else {
            self.stats.files_created = self.stats.files_created.saturating_add(1);
        }
        true
    }

    fn handle_file(
        &mut self,
        rel: &Path,
        dest_path: &Path,
        source: &Observed,
        dest: Option<&Observed>,
    ) -> bool {
        self.stats.files_scanned = self.stats.files_scanned.saturating_add(1);
        let dest_rel = self.destination_rel(rel, dest_path);
        let action = self.file_action(source, dest);
        // Policy skips never supply bytes for a later hardlink.
        if action == FileAction::Skip {
            self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
            return true;
        }
        if action == FileAction::Conflict {
            return self.fail(
                rel,
                "destination entry is not a regular file; refusing to replace it",
            );
        }
        #[cfg(target_os = "macos")]
        if self.options.preserve_xattrs
            && !source.xattrs.is_empty()
            && self.filesystem.fat_family()
            && dest_rel
                .file_name()
                .is_some_and(|name| name.as_bytes().starts_with(b"._"))
        {
            return self.fail(
                rel,
                "macOS cannot preserve xattrs on reserved ._ names on FAT volumes",
            );
        }
        let existed = dest.is_some();

        let hardlink_identity = if self.options.preserve_hardlinks && source.nlink > 1 {
            source.identity
        } else {
            None
        };
        let first_dest =
            hardlink_identity.and_then(|identity| self.hardlinks.get(&identity).cloned());
        if let Some(first) = &first_dest {
            if !self.same_destination_inode(first, &dest_rel) {
                if self.options.dry_run {
                    return self.preview_publication(&dest_rel, existed);
                }
                return match self.link_from(first, &dest_rel, dest_path, rel, dest) {
                    Ok(()) => {
                        if existed {
                            self.stats.files_updated = self.stats.files_updated.saturating_add(1);
                        } else {
                            self.stats.files_created = self.stats.files_created.saturating_add(1);
                        }
                        if !self.queue_removal(rel, &dest_rel, source) {
                            return false;
                        }
                        if self.options.verbose {
                            println!(
                                "{} {} (hardlink)",
                                if existed { "update" } else { "create" },
                                rel.display()
                            );
                        }
                        true
                    }
                    Err(error) => self.fail_error(error),
                };
            }
            self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
            return true;
        }

        if let Some(meta) = dest {
            if action == FileAction::QuickMatch {
                if !self.metadata_matches(source, meta) {
                    if self.options.dry_run {
                        self.stats.files_updated = self.stats.files_updated.saturating_add(1);
                        self.note_hardlink(source, &dest_rel);
                        return true;
                    }
                    // Never chmod or change xattrs through another name's inode.
                    let result = if meta.nlink > 1 {
                        self.copy_atomic(rel, &dest_rel, dest_path, source, Some(meta), true)
                            .map(|_| ())
                    } else {
                        self.apply_metadata_only(rel, &dest_rel, source, meta)
                    };
                    match result {
                        Ok(()) => {
                            self.stats.files_updated = self.stats.files_updated.saturating_add(1);
                            self.note_hardlink(source, &dest_rel);
                            if self.options.verbose {
                                println!("update {}", rel.display());
                            }
                            return true;
                        }
                        Err(error) => return self.fail_error(error),
                    }
                }
                self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
                self.note_hardlink(source, &dest_rel);
                return true;
            }
        }
        if self.options.dry_run {
            self.note_hardlink(source, &dest_rel);
            return self.preview_publication(&dest_rel, existed);
        }
        match self.copy_atomic(rel, &dest_rel, dest_path, source, dest, false) {
            Ok(bytes) => {
                if existed {
                    self.stats.files_updated = self.stats.files_updated.saturating_add(1);
                } else {
                    self.stats.files_created = self.stats.files_created.saturating_add(1);
                }
                self.stats.bytes_transferred = self.stats.bytes_transferred.saturating_add(bytes);
                self.note_hardlink(source, &dest_rel);
                if !self.queue_removal(rel, &dest_rel, source) {
                    return false;
                }
                if self.options.verbose {
                    println!(
                        "{} {}",
                        if existed { "update" } else { "create" },
                        rel.display()
                    );
                }
                true
            }
            Err(error) => self.fail_error(error),
        }
    }

    fn destination_rel(&self, rel: &Path, dest_path: &Path) -> PathBuf {
        dest_path
            .strip_prefix(&self.dest_root)
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| rel.to_path_buf())
    }

    #[allow(clippy::useless_conversion)]
    fn destination_inode(&self, dest_rel: &Path) -> Option<FileIdentity> {
        let root = self.dest_root_fd.as_ref()?;
        let (parent, name) = open_rel_parent_and_name(root, dest_rel).ok()?;
        let c = CString::new(name.as_bytes()).ok()?;
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                c.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return None;
        }
        let mode = u32::from(stat.st_mode);
        if mode & u32::from(libc::S_IFMT) != u32::from(libc::S_IFREG) {
            return None;
        }
        Some(FileIdentity(stat_dev_key(&stat), stat.st_ino))
    }

    fn current_destination_stamp(
        &self,
        dest_rel: &Path,
    ) -> Result<Option<DestinationStamp>, SyncError> {
        let (parent, name) = match self.dest_parent_fd(dest_rel) {
            Some(pair) => pair,
            None => {
                let root = self
                    .dest_root_fd
                    .as_ref()
                    .ok_or_else(|| SyncError::at(dest_rel, "cannot open destination root"))?;
                open_rel_parent_and_name(root, dest_rel)?
            }
        };
        #[cfg(target_os = "macos")]
        if self.filesystem.fat_family() {
            filesystem::protect_sidecar(&parent, &name, dest_rel)?;
        }
        let stat = match stat_no_follow(&parent, &c_string(&name, dest_rel)?) {
            Ok(stat) => stat,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(sync_io_error(
                    dest_rel,
                    "cannot inspect destination entry",
                    &e,
                ))
            }
        };
        Ok(DestinationStamp::capture(&observed_from_stat(
            OsString::new(),
            &stat,
        )))
    }

    fn verify_destination(
        &self,
        dest_rel: &Path,
        expected: Option<&Observed>,
        rel: &Path,
    ) -> Result<(), SyncError> {
        let current = self.current_destination_stamp(dest_rel)?;
        match (expected, current) {
            (None, None) => Ok(()),
            (None, Some(_)) => Err(SyncError::at(rel, "destination entry appeared during sync")),
            (Some(_), None) => Err(SyncError::at(
                rel,
                "destination entry disappeared during sync",
            )),
            (Some(expected), Some(current))
                if DestinationStamp::capture(expected).as_ref() == Some(&current) =>
            {
                Ok(())
            }
            (Some(_), Some(_)) => Err(SyncError::at(rel, "destination entry changed during sync")),
        }
    }

    fn same_destination_inode(&self, left_rel: &Path, right_rel: &Path) -> bool {
        match (
            self.destination_inode(left_rel),
            self.destination_inode(right_rel),
        ) {
            (Some(left), Some(right)) => left == right,
            _ => false,
        }
    }

    fn metadata_matches(&self, source: &Observed, dest: &Observed) -> bool {
        // macOS synthesizes POSIX modes on FAT and exFAT.
        if self.options.preserve_permissions
            && (source.mode & 0o7777) != (dest.mode & 0o7777)
            && !(cfg!(target_os = "macos")
                && self.filesystem.fat_family()
                && dest.on_device(self.root_device))
        {
            return false;
        }
        if self.options.preserve_times && !self.times_match(source, dest) {
            return false;
        }
        if (self.options.preserve_xattrs || self.options.preserve_acls)
            && !xattrs_match(&source.xattrs, &dest.xattrs)
        {
            return false;
        }
        true
    }

    fn apply_metadata_only(
        &mut self,
        rel: &Path,
        dest_rel: &Path,
        source: &Observed,
        dest: &Observed,
    ) -> Result<(), SyncError> {
        let Some((parent_fd, name)) = self.dest_parent_fd(dest_rel) else {
            return Err(SyncError::at(rel, "cannot open destination directory"));
        };
        #[cfg(target_os = "macos")]
        if self.filesystem.fat_family() {
            filesystem::protect_sidecar(&parent_fd, &name, dest_rel)?;
        }
        let original_mode = dest.mode & 0o7777;
        let mut temp_changed = false;
        if (original_mode & 0o400) == 0 {
            self.verify_destination(dest_rel, Some(dest), rel)?;
            fchmodat_fd(&parent_fd, &name, original_mode | 0o600, rel)?;
            temp_changed = true;
        }
        let file = open_at(
            &parent_fd,
            &name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
        .map_err(|error| sync_io_error(rel, "cannot open destination file", &error))?;
        let meta = file
            .metadata()
            .map_err(|error| sync_io_error(rel, "cannot inspect destination file", &error))?;
        let opened = Observed::from_metadata(OsString::new(), &meta);
        if DestinationStamp::capture(&opened) != DestinationStamp::capture(dest) {
            return Err(SyncError::at(rel, "destination entry changed during sync"));
        }
        if meta.nlink() > 1 {
            return Err(SyncError::at(
                rel,
                "destination gained a hardlink during sync",
            ));
        }
        let current_mode = meta.mode() & 0o7777;
        let mut target_mode = if self.options.preserve_permissions {
            source.mode & 0o7777
        } else {
            original_mode
        };
        if self.options.preserve_acls && has_acl_access(&source.xattrs) {
            // chmod derives ACL_MASK from the group triad; keep the
            // source triad (the source mask) instead of the
            // destination's retained/original triad.
            target_mode = (target_mode & !0o070) | (source.mode & 0o070);
        }
        let xattrs_needed = (self.options.preserve_xattrs || self.options.preserve_acls)
            && !xattrs_match(&source.xattrs, &dest.xattrs);
        let time_needed = self.options.preserve_times && !self.times_match(source, dest);
        if xattrs_needed && (current_mode & 0o200) == 0 {
            fchmod_fd(&file, current_mode | 0o600, rel)?;
            temp_changed = true;
        }
        if xattrs_needed {
            if let Err(error) = sync_xattrs_fd(
                &file,
                &source.xattrs,
                self.options.preserve_xattrs,
                self.options.preserve_acls,
                rel,
            ) {
                if temp_changed {
                    fchmod_fd(&file, original_mode, rel)?;
                }
                return Err(error);
            }
        }
        if temp_changed
            || (self.options.preserve_permissions && (target_mode != current_mode || xattrs_needed))
        {
            fchmod_fd(&file, target_mode, rel)?;
        }
        if time_needed {
            futimens_fd(file.as_raw_fd(), source.modified())
                .map_err(|error| sync_io_error(rel, "cannot apply timestamp", &error))?;
        }
        Ok(())
    }

    fn backup_name_key(&self, name: &OsStr) -> Vec<u8> {
        if self.name_order == NameOrder::Raw {
            name.as_bytes().to_vec()
        } else {
            self.name_order.key(name)
        }
    }

    // A backup may run before a later sibling is copied, or after all copies
    // during deferred deletion. Reserve selected names before either phase.
    fn reserve_backup_names(&mut self, rel: &Path, sources: &mut Listing) -> Result<(), SyncError> {
        let suffix = self.backup_name_key(OsStr::new(&self.options.backup_suffix));
        let mut index = 0;
        loop {
            sources.refill(&mut index)?;
            let Some(source) = sources.entries.get(index) else {
                break;
            };
            index += 1;
            let child = rel.join(&source.name);
            if self.excluded(&child, source.kind == Kind::Directory) {
                continue;
            }
            if self.options.backup_dir.is_some() {
                if self.is_protected_backup_dest(&child) {
                    return Err(SyncError::at(
                        &child,
                        "source entry conflicts with backup directory",
                    ));
                }
            } else {
                let key = self.backup_name_key(&source.name);
                if key.ends_with(&suffix) {
                    self.reserved_backups
                        .insert(rel.join(OsString::from_vec(key)));
                }
            }
        }
        sources.rewind()
    }

    fn check_backup_name(&self, rel: &Path) -> Result<(), SyncError> {
        if !self.reserved_backups.is_empty() {
            let mut name = rel.file_name().unwrap_or_default().to_owned();
            name.push(&self.options.backup_suffix);
            let key = rel.with_file_name(OsString::from_vec(self.backup_name_key(&name)));
            if self.reserved_backups.contains(&key) {
                return Err(SyncError::at(rel, "backup conflicts with source entry"));
            }
        }
        Ok(())
    }

    fn backup_parent_fd(
        &self,
        dest_rel: &Path,
        dest_parent_fd: &File,
    ) -> Result<(File, OsString), SyncError> {
        let file_name = dest_rel
            .file_name()
            .ok_or_else(|| SyncError::at(dest_rel, "destination path has no final component"))?;
        let Some(dir) = &self.options.backup_dir else {
            let mut final_name = file_name.to_os_string();
            final_name.push(&self.options.backup_suffix);
            let fd = dest_parent_fd.try_clone().map_err(|error| {
                sync_io_error(dest_rel, "cannot open destination directory", &error)
            })?;
            return Ok((fd, final_name));
        };
        let backup_root = if dir.is_absolute() {
            dir.clone()
        } else {
            self.dest_root.join(dir)
        };
        fs::create_dir_all(&backup_root).map_err(|error| {
            SyncError::at(dest_rel, format!("cannot create backup directory: {error}"))
        })?;
        let mut current = open_root_fd(&backup_root)
            .map_err(|error| sync_io_error(dest_rel, "cannot open backup directory", &error))?;
        let parent_rel = dest_rel.parent().unwrap_or(Path::new(""));
        for component in normal_components(parent_rel) {
            current = match open_at(
                &current,
                &component,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            ) {
                Ok(fd) => fd,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    mkdirat_fd(&current, &component, 0o777).map_err(|error| {
                        sync_io_error(dest_rel, "cannot create backup directory", &error)
                    })?;
                    open_at(
                        &current,
                        &component,
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                    .map_err(|error| {
                        sync_io_error(dest_rel, "cannot open backup directory", &error)
                    })?
                }
                Err(error) => {
                    return Err(sync_io_error(
                        dest_rel,
                        "cannot open backup directory",
                        &error,
                    ));
                }
            };
        }
        Ok((current, file_name.to_os_string()))
    }

    fn backup_dest_rel(&self) -> Option<PathBuf> {
        if !self.options.backup {
            return None;
        }
        let dir = self.options.backup_dir.as_ref()?;
        if dir.is_relative() {
            let mut out = PathBuf::new();
            for component in dir.components() {
                match component {
                    Component::Normal(name) => out.push(name),
                    Component::CurDir => {}
                    Component::ParentDir => {
                        if !out.pop() {
                            return None;
                        }
                    }
                    _ => return None,
                }
            }
            if out.as_os_str().is_empty() {
                return None;
            }
            Some(out)
        } else {
            match dir.strip_prefix(&self.dest_root) {
                Ok(rel) if !rel.as_os_str().is_empty() => Some(rel.to_path_buf()),
                _ => None,
            }
        }
    }

    fn is_protected_backup_dest(&self, dest_rel: &Path) -> bool {
        let Some(prefix) = self.backup_dest_rel() else {
            return false;
        };
        let rel = dest_rel.strip_prefix(&self.root_rel).unwrap_or(dest_rel);
        let mut components = rel.iter();
        prefix.iter().all(|name| {
            components
                .next()
                .is_some_and(|part| self.name_order.compare(part, name).is_eq())
        })
    }

    fn move_to_backup(&mut self, dest_rel: &Path, dest_path: &Path) -> Result<(), SyncError> {
        let Some((dest_parent_fd, dest_name)) = self.dest_parent_fd(dest_rel) else {
            return Err(SyncError::at(dest_rel, "cannot open destination directory"));
        };
        self.check_backup_name(dest_rel)?;
        let (backup_parent_fd, final_name) = self.backup_parent_fd(dest_rel, &dest_parent_fd)?;
        #[cfg(target_os = "macos")]
        if Filesystem::detect(&backup_parent_fd).fat_family() {
            filesystem::protect_sidecar(&backup_parent_fd, &final_name, dest_rel)?;
        }
        renameat_fd(&dest_parent_fd, &dest_name, &backup_parent_fd, &final_name).map_err(
            |error| {
                SyncError::at(
                    dest_rel,
                    format!(
                        "cannot move destination entry to backup ({}): {error}",
                        dest_path.display()
                    ),
                )
            },
        )?;
        // rename succeeds without removing either name when both already
        // refer to the same inode. Never count that as a backup or deletion.
        self.verify_destination(dest_rel, None, dest_rel)?;
        self.stats.backups = self.stats.backups.saturating_add(1);
        let backup_target = if self.options.backup_dir.is_none() {
            let parent = dest_rel.parent().unwrap_or(Path::new(""));
            Some(parent.join(&final_name))
        } else {
            self.backup_dest_rel().map(|prefix| prefix.join(dest_rel))
        };
        if let Some(target) = backup_target {
            self.backed_up_targets.insert(target);
        }
        Ok(())
    }

    fn note_hardlink(&mut self, source: &Observed, dest_rel: &Path) {
        if !self.options.preserve_hardlinks || source.nlink <= 1 {
            return;
        }
        if let Some(identity) = source.identity {
            self.hardlinks
                .entry(identity)
                .or_insert_with(|| dest_rel.to_path_buf());
        }
    }

    fn link_from(
        &mut self,
        first_rel: &Path,
        dest_rel: &Path,
        dest_path: &Path,
        rel: &Path,
        dest: Option<&Observed>,
    ) -> Result<(), SyncError> {
        let Some((dest_parent_fd, dest_name)) = self.dest_parent_fd(dest_rel) else {
            return Err(SyncError::at(rel, "cannot open destination directory"));
        };
        let Some((first_parent_fd, first_name)) = self.dest_parent_fd(first_rel) else {
            return Err(SyncError::at(rel, "cannot open destination directory"));
        };
        let pid = std::process::id();
        let stage_name = loop {
            let counter = self.stage_counter.fetch_add(1, Ordering::Relaxed);
            let name = OsString::from(format!(".sy-stage-linkfile-{pid}-{counter}"));
            match linkat_fd(&first_parent_fd, &first_name, &dest_parent_fd, &name) {
                Ok(()) => break name,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(SyncError::at(
                        rel,
                        format!("cannot create staging hardlink: {error}"),
                    ));
                }
            }
        };
        if let Err(error) = self.verify_destination(dest_rel, dest, rel) {
            let _ = unlinkat_fd(&dest_parent_fd, &stage_name, 0);
            return Err(error);
        }
        if self.options.backup && dest.is_some() {
            if let Err(error) = self.move_to_backup(dest_rel, dest_path) {
                let _ = unlinkat_fd(&dest_parent_fd, &stage_name, 0);
                return Err(error);
            }
        }
        if let Err(error) = renameat_fd(&dest_parent_fd, &stage_name, &dest_parent_fd, &dest_name) {
            let _ = unlinkat_fd(&dest_parent_fd, &stage_name, 0);
            return Err(SyncError::at(
                rel,
                format!("cannot publish staged hardlink: {error}"),
            ));
        }
        Ok(())
    }

    fn copy_atomic(
        &mut self,
        rel: &Path,
        dest_rel: &Path,
        dest_path: &Path,
        source: &Observed,
        dest: Option<&Observed>,
        isolate_metadata: bool,
    ) -> Result<u64, SyncError> {
        let Some((parent_fd, dest_name)) = self.dest_parent_fd(dest_rel) else {
            return Err(SyncError::at(rel, "cannot open destination directory"));
        };
        let pid = std::process::id();
        let (mut stage, stage_name) = loop {
            let counter = self.stage_counter.fetch_add(1, Ordering::Relaxed);
            let name = OsString::from(format!(".sy-stage-{pid}-{counter}"));
            match create_at(&parent_fd, &name, 0o600) {
                Ok(file) => break (file, name),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(SyncError::at(
                        rel,
                        format!("cannot create staging file: {error}"),
                    ));
                }
            }
        };
        let cleanup = |name: &OsStr| {
            let _ = unlinkat_fd(&parent_fd, name, 0);
        };
        let prepared = if isolate_metadata {
            // Quick checks (notably --size-only) selected destination bytes.
            // Don't replace those bytes with a possibly different source.
            Some((|| {
                let mut original = open_at(
                    &parent_fd,
                    &dest_name,
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                )
                .map_err(|e| sync_io_error(rel, "cannot isolate destination metadata", &e))?;
                let before = original
                    .metadata()
                    .map_err(|e| sync_io_error(rel, "cannot inspect destination", &e))?;
                if !before.is_file()
                    || Some(metadata_identity(&before)) != dest.and_then(|d| d.identity)
                {
                    return Err(SyncError::at(rel, "destination entry changed during sync"));
                }
                let bytes = io::copy(&mut original, &mut stage)
                    .map_err(|e| sync_io_error(rel, "cannot isolate destination metadata", &e))?;
                let after = original
                    .metadata()
                    .map_err(|e| sync_io_error(rel, "cannot inspect destination", &e))?;
                if bytes != source.size
                    || after.len() != bytes
                    || before.modified().ok() != after.modified().ok()
                {
                    return Err(SyncError::at(
                        rel,
                        "destination changed during metadata update",
                    ));
                }
                Ok(bytes)
            })())
        } else if self.options.delta
            && source.size >= DELTA_MIN_BYTES
            && self.access.supports_delta()
            && dest.is_some()
        {
            match open_at(
                &parent_fd,
                &dest_name,
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            ) {
                Ok(mut basis) => self.access.try_delta(rel, source, &mut basis, &mut stage),
                Err(_) => None,
            }
        } else {
            None
        };
        let mut buffer = std::mem::take(&mut self.scratch);
        if buffer.is_empty() {
            buffer = vec![0u8; MAX_CHUNK_BYTES];
        }
        let read_result = match prepared {
            Some(result) => result,
            None => match self.access.open_file(rel, source) {
                Ok(mut input) => (|| -> Result<u64, SyncError> {
                    let mut total: u64 = 0;
                    loop {
                        if self.options.cancelled.load(Ordering::Acquire) {
                            return Err(SyncError::at(rel, "cancelled"));
                        }
                        let read = input.read_chunk(&mut buffer)?;
                        if read == 0 {
                            break;
                        }
                        if read as u64 > source.size - total {
                            return Err(SyncError::at(rel, "source file grew during read"));
                        }
                        write_stage_chunk(&mut stage, &buffer[..read], total, source.size)
                            .map_err(|error| {
                                SyncError::at(rel, format!("cannot write staging file: {error}"))
                            })?;
                        total += read as u64;
                    }
                    stage.flush().map_err(|error| {
                        SyncError::at(rel, format!("cannot flush staging file: {error}"))
                    })?;
                    if total != source.size {
                        return Err(SyncError::at(rel, "source file changed during read"));
                    }
                    input.finish(source)?;
                    Ok(total)
                })(),
                Err(error) => Err(error),
            },
        };
        self.scratch = buffer;
        let bytes = match read_result {
            Ok(bytes) => bytes,
            Err(error) => {
                drop(stage);
                cleanup(&stage_name);
                return Err(error);
            }
        };
        let mut desired_mode = if self.options.preserve_permissions {
            source.mode & 0o7777
        } else if let Some(meta) = dest {
            meta.mode & 0o7777
        } else {
            source.mode & 0o777 & !self.umask
        };
        if self.options.preserve_acls && has_acl_access(&source.xattrs) {
            // chmod derives ACL_MASK from the group triad; keep the
            // source triad (the source mask) instead of the
            // umask-masked/retained triad.
            desired_mode = (desired_mode & !0o070) | (source.mode & 0o070);
        }
        let metadata_result: Result<(), SyncError> = (|| {
            sync_xattrs_fd(
                &stage,
                &source.xattrs,
                self.options.preserve_xattrs,
                self.options.preserve_acls,
                rel,
            )?;
            fchmod_fd(&stage, desired_mode, rel)?;
            if self.options.preserve_times || isolate_metadata {
                let modified = if self.options.preserve_times {
                    source.modified()
                } else {
                    dest.map_or_else(|| source.modified(), Observed::modified)
                };
                futimens_fd(stage.as_raw_fd(), modified)
                    .map_err(|error| sync_io_error(rel, "cannot apply timestamp", &error))?;
            }
            Ok(())
        })();
        if let Err(error) = metadata_result {
            drop(stage);
            cleanup(&stage_name);
            return Err(error);
        }
        drop(stage);
        if self.options.cancelled.load(Ordering::Acquire) {
            cleanup(&stage_name);
            return Err(SyncError::at(rel, "cancelled"));
        }
        if let Err(error) = self.verify_destination(dest_rel, dest, rel) {
            cleanup(&stage_name);
            return Err(error);
        }
        if self.options.backup && dest.is_some() {
            if let Err(error) = self.move_to_backup(dest_rel, dest_path) {
                cleanup(&stage_name);
                return Err(error);
            }
        }
        if let Err(error) = renameat_fd(&parent_fd, &stage_name, &parent_fd, &dest_name) {
            cleanup(&stage_name);
            return Err(SyncError::at(
                rel,
                format!("cannot publish staged file: {error}"),
            ));
        }
        Ok(bytes)
    }

    fn handle_symlink(
        &mut self,
        rel: &Path,
        dest_path: &Path,
        source: &Observed,
        dest: Option<&Observed>,
    ) -> bool {
        self.stats.files_scanned = self.stats.files_scanned.saturating_add(1);
        if self.options.existing_only && dest.is_none() {
            self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
            return true;
        }
        if self.options.ignore_existing && dest.is_some() {
            self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
            return true;
        }
        #[cfg(not(target_os = "macos"))]
        if self.options.preserve_xattrs && !source.xattrs.is_empty() {
            return self.fail(
                rel,
                "destination cannot preserve symlink extended attributes",
            );
        }
        let target = match self.access.read_link(rel) {
            Ok(target) => target,
            Err(error) => return self.fail_error(error),
        };
        let dest_rel = self.destination_rel(rel, dest_path);
        if let Some(meta) = dest {
            if meta.kind == Kind::Symlink {
                let existing_target = match self.dest_root_fd.as_ref() {
                    Some(root) => read_rel_link(root, &dest_rel).ok(),
                    None => fs::read_link(dest_path).ok(),
                };
                if existing_target
                    .as_ref()
                    .is_some_and(|p| p.as_os_str() == target.as_os_str())
                    && (!self.options.preserve_xattrs || xattrs_match(&source.xattrs, &meta.xattrs))
                {
                    if self.options.preserve_times && !self.times_match(source, meta) {
                        if self.options.dry_run {
                            self.stats.files_updated = self.stats.files_updated.saturating_add(1);
                            return true;
                        }
                        if let Err(error) = self.verify_destination(&dest_rel, dest, rel) {
                            return self.fail_error(error);
                        }
                        let Some((parent_fd, dest_name)) = self.dest_parent_fd(&dest_rel) else {
                            return self.fail(rel, "cannot open destination directory");
                        };
                        if let Err(error) =
                            utimensat_fd(&parent_fd, &dest_name, source.modified(), rel)
                        {
                            return self.fail_error(error);
                        }
                        self.stats.files_updated = self.stats.files_updated.saturating_add(1);
                        if self.options.verbose {
                            println!("update {} -> {}", rel.display(), target.display());
                        }
                        return true;
                    }
                    self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
                    return true;
                }
            } else if meta.kind == Kind::Directory {
                return self.fail(rel, "source symlink would replace a destination directory");
            } else if meta.kind == Kind::Special {
                return self.fail(
                    rel,
                    "source symlink would replace a special destination entry",
                );
            }
        }
        let existed = dest.is_some();
        if self.options.dry_run {
            return self.preview_publication(&dest_rel, existed);
        }
        let Some((parent_fd, dest_name)) = self.dest_parent_fd(&dest_rel) else {
            return self.fail(rel, "cannot open destination directory");
        };
        let pid = std::process::id();
        let stage_name = loop {
            let counter = self.stage_counter.fetch_add(1, Ordering::Relaxed);
            let name = OsString::from(format!(".sy-stage-link-{pid}-{counter}"));
            match symlinkat_fd(&target, &parent_fd, &name) {
                Ok(()) => break name,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return self.fail_io(rel, "cannot create staging symlink", &error),
            }
        };
        #[cfg(target_os = "macos")]
        if self.options.preserve_xattrs {
            let applied = open_symlink(&parent_fd, &stage_name, rel)
                .and_then(|link| sync_xattrs_fd(&link, &source.xattrs, true, false, rel));
            if let Err(error) = applied {
                let _ = unlinkat_fd(&parent_fd, &stage_name, 0);
                return self.fail_error(error);
            }
        }
        if self.options.preserve_times {
            if let Err(error) = utimensat_fd(&parent_fd, &stage_name, source.modified(), rel) {
                let _ = unlinkat_fd(&parent_fd, &stage_name, 0);
                return self.fail_error(error);
            }
        }
        if let Err(error) = self.verify_destination(&dest_rel, dest, rel) {
            let _ = unlinkat_fd(&parent_fd, &stage_name, 0);
            return self.fail_error(error);
        }
        if self.options.backup && dest.is_some() {
            if let Err(error) = self.move_to_backup(&dest_rel, dest_path) {
                let _ = unlinkat_fd(&parent_fd, &stage_name, 0);
                return self.fail_error(error);
            }
        }
        if let Err(error) = renameat_fd(&parent_fd, &stage_name, &parent_fd, &dest_name) {
            let _ = unlinkat_fd(&parent_fd, &stage_name, 0);
            return self.fail_io(rel, "cannot publish staged symlink", &error);
        }
        if existed {
            self.stats.files_updated = self.stats.files_updated.saturating_add(1);
        } else {
            self.stats.files_created = self.stats.files_created.saturating_add(1);
        }
        if !self.queue_removal(rel, &dest_rel, source) {
            return false;
        }
        if self.options.verbose {
            println!(
                "{} {} -> {}",
                if existed { "update" } else { "create" },
                rel.display(),
                target.display()
            );
        }
        true
    }

    // True only if this name will disappear. A protected descendant
    // retains every ancestor, even when siblings were deleted.
    fn plan_delete(
        &mut self,
        rel: &Path,
        path: &Path,
        entry: &Observed,
    ) -> Result<bool, SyncError> {
        if (self.excluded(rel, entry.kind == Kind::Directory) && !self.options.delete_excluded)
            || self.is_protected_backup_dest(rel)
            || self.backed_up_targets.contains(rel)
        {
            return Ok(false);
        }
        self.verify_destination(rel, Some(entry), rel)?;
        let directory = entry.kind == Kind::Directory;
        if !directory {
            self.check_backup_name(rel)?;
        }
        if directory {
            let mut all_removed = true;
            let mut listing = self.take_dest_listing(rel, path)?;
            let mut index = 0;
            loop {
                listing.refill(&mut index)?;
                let Some(child) = listing.entries.get(index) else {
                    break;
                };
                index += 1;
                all_removed &=
                    self.plan_delete(&rel.join(&child.name), &path.join(&child.name), child)?;
            }
            if !all_removed {
                return Ok(false);
            }
        }
        if self.options.cancelled.load(Ordering::Acquire) {
            return Err(SyncError::at(rel, "cancelled"));
        }
        if self
            .options
            .max_delete
            .is_some_and(|max| self.deletes.len() >= max)
        {
            return Err(SyncError::at(rel, "maximum number of deletions exceeded"));
        }
        self.deletes.push(PendingDelete {
            rel: rel.into(),
            expected: DestinationStamp::capture(entry)
                .ok_or_else(|| SyncError::at(rel, "missing deletion identity"))?,
        })?;
        // A suffix backup leaves a new name in the same parent.
        Ok(directory || !self.options.backup || self.options.backup_dir.is_some())
    }

    fn finish_deletes(&mut self) -> Result<(), SyncError> {
        for item in self.deletes.drain() {
            let item = item?;
            let rel = Path::new(&item.rel);
            if self.options.cancelled.load(Ordering::Acquire) {
                return Err(SyncError::at(rel, "cancelled"));
            }
            if self.backed_up_targets.contains(rel) {
                continue;
            }
            if self.current_destination_stamp(rel)?.as_ref() != Some(&item.expected) {
                return Err(SyncError::at(
                    rel,
                    "destination entry changed before deletion",
                ));
            }
            if !self.options.dry_run {
                if self.options.backup && item.expected.kind != Kind::Directory {
                    self.move_to_backup(rel, &self.dest_root.join(rel))?;
                } else {
                    let (parent, name) = self
                        .dest_parent_fd(rel)
                        .ok_or_else(|| SyncError::at(rel, "cannot open destination directory"))?;
                    let flags = if item.expected.kind == Kind::Directory {
                        libc::AT_REMOVEDIR
                    } else {
                        0
                    };
                    unlinkat_fd(&parent, &name, flags)
                        .map_err(|e| sync_io_error(rel, "cannot remove destination entry", &e))?;
                }
            }
            self.stats.entries_deleted = self.stats.entries_deleted.saturating_add(1);
        }
        Ok(())
    }

    fn count_deletable(
        &mut self,
        rel: &Path,
        dest_dir: &Path,
        source_present: bool,
    ) -> Result<(u64, bool), SyncError> {
        let mut sources = if source_present {
            self.access.listing(rel, &self.options.cancelled)?
        } else {
            Listing::memory(Vec::new())
        };
        let mut destinations = self.list_dest(rel, dest_dir)?;
        let order = self.prepare_merge(&mut sources, &mut destinations)?;
        let (mut si, mut di) = (0, 0);
        let mut total: u64 = 0;
        let mut all = true;
        loop {
            destinations.refill(&mut di)?;
            let Some(dest) = destinations.entries.get(di) else {
                break;
            };
            di += 1;
            if self.options.cancelled.load(Ordering::Acquire) {
                return Err(SyncError::at(rel, "cancelled"));
            }
            let child_rel = rel.join(&dest.name);
            if self.is_protected_backup_dest(&child_rel) {
                all = false;
                continue;
            }
            // Use the same ordering as the execution pass.
            loop {
                sources.refill(&mut si)?;
                if sources
                    .entries
                    .get(si)
                    .is_some_and(|s| order.compare(&s.name, &dest.name).is_lt())
                {
                    si += 1;
                } else {
                    break;
                }
            }
            if let Some(source) = sources
                .entries
                .get(si)
                .filter(|s| order.compare(&s.name, &dest.name).is_eq())
            {
                self.verify_alias(rel, source, dest)?;
                let child_rel = rel.join(&source.name);
                si += 1;
                let source_excluded = self.excluded(&child_rel, source.kind == Kind::Directory);
                if source_excluded {
                    if !self.options.delete_excluded {
                        all = false;
                        continue;
                    }
                } else if dest.kind == Kind::Directory && source.kind == Kind::Directory {
                    let (count, full) =
                        self.count_deletable(&child_rel, &dest_dir.join(&dest.name), true)?;
                    total = total.saturating_add(count);
                    if !full {
                        all = false;
                    }
                    continue;
                } else {
                    continue;
                }
            }
            let dest_excluded = self.excluded(&child_rel, dest.kind == Kind::Directory);
            if dest_excluded && !self.options.delete_excluded {
                all = false;
                continue;
            }
            if dest.kind == Kind::Directory {
                let (count, full) =
                    self.count_deletable(&child_rel, &dest_dir.join(&dest.name), false)?;
                total = total.saturating_add(count);
                if full {
                    total = total.saturating_add(1);
                } else {
                    all = false;
                }
            } else {
                total = total.saturating_add(1);
                if self.options.backup && self.options.backup_dir.is_none() {
                    all = false;
                }
            }
        }
        // Only raw listings can be reused for batch selection.
        if order == NameOrder::Raw {
            self.cache_preflight(rel, source_present.then_some(sources), destinations)?;
        }
        Ok((total, all))
    }

    fn finalize_directory(
        &mut self,
        rel: &Path,
        source_obs: Option<&Observed>,
        identity: Option<FileIdentity>,
        dest_created: bool,
    ) -> bool {
        if self.options.dry_run {
            return true;
        }
        let Some(source) = source_obs else {
            return true;
        };
        let Some(dir_fd) = self.dest_dir_fd(rel) else {
            return self.fail(rel, "cannot open destination directory");
        };
        let meta = match dir_fd.metadata() {
            Ok(meta) => meta,
            Err(error) => return self.fail_io(rel, "cannot inspect destination directory", &error),
        };
        if identity.is_some_and(|expected| metadata_identity(&meta) != expected) {
            return self.fail(rel, "destination directory changed during sync");
        }
        let original_mode = meta.mode() & 0o7777;
        let desired_mode = if self.options.preserve_permissions {
            Some(source.mode & 0o7777)
        } else if dest_created {
            Some(source.mode & 0o777 & !self.umask)
        } else {
            None
        };
        let desired_mode = desired_mode.map(|mode| {
            if self.options.preserve_acls && has_acl_access(&source.xattrs) {
                (mode & !0o070) | (source.mode & 0o070)
            } else {
                mode
            }
        });
        let manage_xattrs = self.options.preserve_xattrs || self.options.preserve_acls;
        let mut temp_changed = false;
        if manage_xattrs {
            if (original_mode & 0o200) == 0 {
                if let Err(error) = fchmod_fd(&dir_fd, original_mode | 0o600, rel) {
                    return self.fail_error(error);
                }
                temp_changed = true;
            }
            if let Err(error) = sync_xattrs_fd(
                &dir_fd,
                &source.xattrs,
                self.options.preserve_xattrs,
                self.options.preserve_acls,
                rel,
            ) {
                if temp_changed {
                    if let Err(restore_error) = fchmod_fd(&dir_fd, original_mode, rel) {
                        return self.fail_error(restore_error);
                    }
                }
                return self.fail_error(error);
            }
        }
        if let Some(mode) = desired_mode {
            if let Err(error) = fchmod_fd(&dir_fd, mode, rel) {
                return self.fail_error(error);
            }
        } else if temp_changed {
            let restore_mode = if self.options.preserve_acls && has_acl_access(&source.xattrs) {
                (original_mode & !0o070) | (source.mode & 0o070)
            } else {
                original_mode
            };
            if let Err(error) = fchmod_fd(&dir_fd, restore_mode, rel) {
                return self.fail_error(error);
            }
        }
        if self.options.preserve_times {
            if let Err(error) = futimens_fd(dir_fd.as_raw_fd(), source.modified())
                .map_err(|error| sync_io_error(rel, "cannot apply directory timestamp", &error))
            {
                return self.fail_error(error);
            }
        }
        true
    }
}

fn has_acl_access(xattrs: &[(OsString, Vec<u8>)]) -> bool {
    xattrs
        .iter()
        .any(|(name, _)| name.as_os_str() == ACL_XATTR_NAMES[0])
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn times_within(
    source: &Observed,
    dest: &Observed,
    window_seconds: u64,
    filesystem: Filesystem,
    root_device: Option<u64>,
) -> bool {
    if dest.on_device(root_device) && filesystem.stores(source, dest) {
        return true;
    }
    let source_time = source.modified();
    let dest_time = dest.modified();
    let diff = if source_time >= dest_time {
        source_time.duration_since(dest_time).unwrap_or_default()
    } else {
        dest_time.duration_since(source_time).unwrap_or_default()
    };
    diff <= Duration::from_secs(window_seconds)
}

fn pattern_matches(pattern: &str, rel: &Path, is_dir: bool) -> bool {
    let (pattern, dir_only) = match pattern.strip_suffix('/') {
        Some(stripped) => (stripped, true),
        None => (pattern, false),
    };
    if dir_only && !is_dir {
        return false;
    }
    let anchored = pattern.starts_with('/') || pattern.contains('/');
    let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
    let rel_text = rel.to_string_lossy();
    if anchored {
        glob_match(pattern.as_bytes(), rel_text.as_bytes())
    } else {
        let base = rel_text.rsplit('/').next().unwrap_or(&rel_text);
        glob_match(pattern.as_bytes(), base.as_bytes())
    }
}

fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    if pattern.is_empty() {
        return text.is_empty();
    }
    if pattern.starts_with(b"**/") {
        if glob_match(&pattern[3..], text) {
            return true;
        }
        for index in 0..text.len() {
            if text[index] == b'/' && glob_match(pattern, &text[index + 1..]) {
                return true;
            }
        }
        return false;
    }
    if pattern.starts_with(b"**") {
        for index in 0..=text.len() {
            if glob_match(&pattern[2..], &text[index..]) {
                return true;
            }
        }
        return false;
    }
    if text.is_empty() {
        return false;
    }
    match pattern[0] {
        b'*' => {
            let mut index = 0;
            loop {
                if glob_match(&pattern[1..], &text[index..]) {
                    return true;
                }
                if index >= text.len() || text[index] == b'/' {
                    return false;
                }
                index += 1;
            }
        }
        b'?' => text[0] != b'/' && glob_match(&pattern[1..], &text[1..]),
        literal => literal == text[0] && glob_match(&pattern[1..], &text[1..]),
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

fn futimens_fd(fd: std::os::fd::RawFd, time: SystemTime) -> io::Result<()> {
    let times = [omit_timespec(), system_time_timespec(time)];
    if unsafe { libc::futimens(fd, times.as_ptr()) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn utimensat_fd(dir: &File, name: &OsStr, time: SystemTime, rel: &Path) -> Result<(), SyncError> {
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

pub(crate) type DeltaSignature = HashMap<u32, Vec<(u64, u64)>>;

pub(crate) enum DeltaOp<'a> {
    Copy { offset: u64, len: u64 },
    Data(&'a [u8]),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct SignatureEntry {
    pub weak: u32,
    pub offset: u64,
    pub strong: u64,
}

fn weak_of(window: &[u8]) -> u32 {
    // Same polynomial as the byte-wise form (257-byte rolling,
    // wrapping u32), evaluated four bytes per multiply so the
    // dependency chain is four times shorter.
    const BASE4: u32 = 257u32.wrapping_pow(4);
    let mut hash: u32 = 0;
    let (chunks, remainder) = window.as_chunks::<4>();
    for chunk in chunks {
        let combined = (chunk[0] as u32)
            .wrapping_mul(257u32.wrapping_pow(3))
            .wrapping_add((chunk[1] as u32).wrapping_mul(257 * 257))
            .wrapping_add((chunk[2] as u32).wrapping_mul(257))
            .wrapping_add(chunk[3] as u32);
        hash = hash.wrapping_mul(BASE4).wrapping_add(combined);
    }
    for &byte in remainder {
        hash = hash.wrapping_mul(257).wrapping_add(byte as u32);
    }
    hash
}

pub(crate) fn delta_block_size(dest_len: u64) -> usize {
    let mut block = 1024usize;
    while (block as u64) * (block as u64) < dest_len && block < 64 * 1024 {
        block *= 2;
    }
    block
}

pub(crate) fn strong_crypto(window: &[u8]) -> u64 {
    let digest = blake3::hash(window);
    u64::from_le_bytes(digest.as_bytes()[..8].try_into().expect("8 bytes"))
}

pub(crate) fn build_signature(
    dest: &mut File,
    size: u64,
    block: usize,
    rel: &Path,
    cancelled: &AtomicBool,
) -> Result<Vec<SignatureEntry>, SyncError> {
    let count = size / block as u64;
    let mut entries = Vec::with_capacity(count as usize);
    let mut buffer = vec![0u8; block];
    for i in 0..count {
        if cancelled.load(Ordering::Acquire) {
            return Err(SyncError::at(rel, "cancelled"));
        }
        dest.read_exact(&mut buffer)
            .map_err(|e| sync_io_error(rel, "delta read failed", &e))?;
        entries.push(SignatureEntry {
            weak: weak_of(&buffer),
            offset: i * block as u64,
            strong: strong_crypto(&buffer),
        });
    }
    Ok(entries)
}

const SCAN_BYTES: usize = 256 * 1024;

pub(crate) fn stream_delta(
    source: &mut impl Read,
    size: u64,
    block: usize,
    signature: &DeltaSignature,
    mut emit: impl FnMut(DeltaOp<'_>) -> io::Result<()>,
) -> io::Result<blake3::Hash> {
    if !(1..=SCAN_BYTES).contains(&block) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid delta block size",
        ));
    }
    // Bitset prefilter over signature weaks: slide positions
    // almost never match, and a bit test is far cheaper than a
    // hash-map probe per byte.
    const PREFILTER_BITS: usize = 1 << 20;
    let mut prefilter = vec![0u64; PREFILTER_BITS / 64];
    for weak in signature.keys() {
        let slot = (*weak).wrapping_mul(0x9E37_79B1) as usize & (PREFILTER_BITS - 1);
        prefilter[slot / 64] |= 1u64 << (slot % 64);
    }
    let factor = 257u32.wrapping_pow(block as u32 - 1);
    let mut buffer = vec![0; SCAN_BYTES + block - 1];
    let mut hasher = blake3::Hasher::new();
    let mut carry = 0;
    let mut remaining = size;
    while remaining > 0 {
        let read = remaining.min((buffer.len() - carry) as u64) as usize;
        let filled = carry + read;
        source.read_exact(&mut buffer[carry..filled])?;
        hasher.update(&buffer[carry..filled]);
        remaining -= read as u64;
        let mut index = 0;
        let mut copy = None::<(u64, u64)>;
        while index + block <= filled {
            let start = index;
            let mut weak = weak_of(&buffer[index..index + block]);
            // Keep the common byte-at-a-time miss path independent of
            // pending output and only recompute the hash after a match.
            let matched = loop {
                let slot = weak.wrapping_mul(0x9E37_79B1) as usize & (PREFILTER_BITS - 1);
                if prefilter[slot / 64] & (1u64 << (slot % 64)) != 0 {
                    if let Some(candidates) = signature.get(&weak) {
                        let strong = strong_crypto(&buffer[index..index + block]);
                        if let Some(&(offset, _)) =
                            candidates.iter().find(|(_, hash)| *hash == strong)
                        {
                            break Some(offset);
                        }
                    }
                }
                if index + block == filled {
                    index += 1;
                    break None;
                }
                weak = weak
                    .wrapping_sub((buffer[index] as u32).wrapping_mul(factor))
                    .wrapping_mul(257)
                    .wrapping_add(buffer[index + block] as u32);
                index += 1;
            };
            if let Some((offset, len)) = copy.take() {
                if start == index && offset.checked_add(len) == matched && matched.is_some() {
                    copy = Some((offset, len + block as u64));
                    index += block;
                    continue;
                }
                emit(DeltaOp::Copy { offset, len })?;
            }
            if start < index {
                emit(DeltaOp::Data(&buffer[start..index]))?;
            }
            if let Some(offset) = matched {
                copy = Some((offset, block as u64));
                index += block;
            }
        }
        if let Some((offset, len)) = copy {
            emit(DeltaOp::Copy { offset, len })?;
        }
        // Preserve every incomplete window across refills. Only new bytes
        // enter the digest; the final incomplete window is literal data.
        if remaining == 0 && index < filled {
            emit(DeltaOp::Data(&buffer[index..filled]))?;
            break;
        }
        carry = filled - index;
        buffer.copy_within(index..filled, 0);
    }
    Ok(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exfat_matches_only_the_stored_tick_on_the_destination_device() {
        let mut src = Observed::from_metadata("file".into(), &fs::metadata(".").unwrap());
        src.modified_nanoseconds = 129_999_999;
        let mut dst = src.clone();
        dst.identity = Some(FileIdentity(7, 1));
        dst.modified_nanoseconds = 120_000_000;
        assert!(times_within(&src, &dst, 0, Filesystem::Exfat, Some(7)));
        assert!(!times_within(&src, &dst, 0, Filesystem::Exfat, None));
        assert!(!times_within(&src, &dst, 0, Filesystem::Exfat, Some(8)));
        dst.modified_nanoseconds = 130_000_000;
        assert!(!times_within(&src, &dst, 0, Filesystem::Exfat, Some(7)));
        assert!(times_within(&src, &dst, 1, Filesystem::Exfat, Some(7)));
        dst.modified_nanoseconds = 120_000_000;
        dst.modified_seconds -= 1;
        assert!(!times_within(&src, &dst, 0, Filesystem::Exfat, Some(7)));
    }

    #[test]
    fn delta_carries_shifted_windows_and_coalesces_adjacent_matches() {
        let block = 1024;
        let mut input = vec![1; SCAN_BYTES + 13];
        let mut signature = DeltaSignature::new();
        for (i, value) in [2, 3].into_iter().enumerate() {
            let bytes = vec![value; block];
            signature
                .entry(weak_of(&bytes))
                .or_default()
                .push(((i * block) as u64, strong_crypto(&bytes)));
            input.extend(bytes);
        }
        input.extend(b"tail");
        let mut copies = Vec::new();
        let mut literals = Vec::new();
        let hash = stream_delta(
            &mut input.as_slice(),
            input.len() as u64,
            block,
            &signature,
            |op| {
                match op {
                    DeltaOp::Data(data) => literals.extend_from_slice(data),
                    DeltaOp::Copy { offset, len } => copies.push((literals.len(), offset, len)),
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(hash, blake3::hash(&input));
        assert_eq!(copies, [(SCAN_BYTES + 13, 0, 2048)]);
        assert_eq!(&literals[SCAN_BYTES + 13..], b"tail");
    }

    #[test]
    fn generated_deltas_reconstruct_source_bytes() {
        for seed in 0..128u64 {
            let mut state = seed;
            let mut pick = |limit: usize| {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                (state >> 32) as usize % limit
            };
            let block = 1024 << pick(3);
            let mut basis = Vec::new();
            let mut signature = DeltaSignature::new();
            for _ in 0..12 {
                // Repeated blocks give the encoder several valid copy offsets.
                let bytes = vec![pick(6) as u8; block];
                signature
                    .entry(weak_of(&bytes))
                    .or_default()
                    .push((basis.len() as u64, strong_crypto(&bytes)));
                basis.extend(bytes);
            }
            let mut source = basis.clone();
            for _ in 0..8 {
                let start = pick(source.len() + 1);
                let end = (start + pick(block + 1)).min(source.len());
                let replacement = vec![pick(256) as u8; pick(block + 1)];
                source.splice(start..end, replacement);
            }
            let mut rebuilt = Vec::new();
            let hash = stream_delta(
                &mut source.as_slice(),
                source.len() as u64,
                block,
                &signature,
                |op| {
                    match op {
                        DeltaOp::Data(data) => rebuilt.extend_from_slice(data),
                        DeltaOp::Copy { offset, len } => {
                            let start = offset as usize;
                            rebuilt.extend_from_slice(&basis[start..start + len as usize]);
                        }
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert!(rebuilt == source, "delta reconstruction seed {seed}");
            assert_eq!(hash, blake3::hash(&source), "seed {seed}");
        }
    }

    #[test]
    fn delta_stops_on_truncation_or_failed_output() {
        let sig = DeltaSignature::new();
        let mut input = &[0u8; 3][..];
        assert!(stream_delta(&mut input, 3, 0, &sig, |_| Ok(())).is_err());
        assert_eq!(
            stream_delta(&mut input, 4, 1024, &sig, |_| Ok(()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        let mut source = io::repeat(0).take(4 * SCAN_BYTES as u64);
        assert!(
            stream_delta(&mut source, 4 * SCAN_BYTES as u64, 1024, &sig, |_| Err(
                io::ErrorKind::BrokenPipe.into()
            ))
            .is_err()
        );
        assert!(source.limit() > 2 * SCAN_BYTES as u64);
    }

    #[test]
    fn rolling_weak_matches_direct_computation() {
        let data: Vec<u8> = (0..=255u16).map(|value| value as u8).collect();
        let block = 64usize;
        let factor = (1..block).fold(1u32, |acc, _| acc.wrapping_mul(257));
        let mut weak = weak_of(&data[..block]);
        for index in 0..data.len() - block {
            assert_eq!(weak, weak_of(&data[index..index + block]), "at {index}");
            if index + block < data.len() {
                weak = weak
                    .wrapping_sub((data[index] as u32).wrapping_mul(factor))
                    .wrapping_mul(257)
                    .wrapping_add(data[index + block] as u32);
            }
        }
    }
    #[test]
    fn rejected_xattr_restores_read_only_destination_modes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut access = LocalAccess::new(root, false);
        let options = Options {
            preserve_xattrs: true,
            ..Options::default()
        };
        let mut engine = Engine::new(&mut access, options, root, Path::new(""));
        assert!(engine.hold_dest_root(root));
        for (name, mode) in [("file", 0o444), ("dir", 0o555)] {
            let path = root.join(name);
            if name == "dir" {
                fs::create_dir(&path).unwrap();
            } else {
                fs::write(&path, b"original").unwrap();
            }
            let file = File::open(&path).unwrap();
            let rel = Path::new(name);
            fchmod_fd(&file, mode, rel).unwrap();
            let dest = engine.observe_destination(rel).unwrap().unwrap();
            let mut source = dest.clone();
            source.xattrs.push(("user.invalid\0name".into(), vec![1]));
            if name == "dir" {
                assert!(!engine.finalize_directory(rel, Some(&source), dest.identity, false));
            } else {
                assert!(engine
                    .apply_metadata_only(rel, rel, &source, &dest)
                    .is_err());
            }
            assert_eq!(file.metadata().unwrap().mode() & 0o777, mode);
        }
    }

    #[test]
    fn file_batches_bound_empty_files_and_payload_separately() {
        let root = Path::new(".");
        let mut access = LocalAccess::new(root, false);
        let mut engine = Engine::new(&mut access, Options::default(), root, root);
        let mut sources: Vec<_> = (0..=BATCH_FILES)
            .map(|index| Observed {
                name: format!("f{index:04}").into(),
                kind: Kind::File,
                size: 0,
                modified_seconds: 0,
                modified_nanoseconds: 0,
                mode: 0o644,
                nlink: 1,
                xattrs: vec![],
                identity: None,
            })
            .collect();
        let batch = engine.file_batch(root, &sources, &[], None, NameOrder::Raw);
        assert_eq!(batch.len(), BATCH_FILES);
        let long_dir = PathBuf::from("x".repeat(1024));
        let batch = engine.file_batch(&long_dir, &sources, &[], None, NameOrder::Raw);
        assert_eq!(batch.len(), BATCH_PATH_BYTES / (1024 + 1 + 5));

        for file in &mut sources[..8] {
            file.size = BATCH_BYTES / 8;
        }
        sources[9].size = 1;
        let batch = engine.file_batch(root, &sources, &[], None, NameOrder::Raw);
        assert_eq!(batch.len(), 9);
        assert_eq!(batch.iter().map(|file| file.size).sum::<u64>(), BATCH_BYTES);
    }

    #[test]
    fn validate_rel_rejects_escapes() {
        for rel in ["../x", "a/../../x", "/etc/passwd", "a/../b"] {
            assert!(
                validate_rel(Path::new(rel)).is_err(),
                "{rel} must be rejected"
            );
        }
        for rel in ["", ".", "a/b/c", "a/./b", "file.txt"] {
            assert!(
                validate_rel(Path::new(rel)).is_ok(),
                "{rel} must be accepted"
            );
        }
    }

    #[test]
    fn pre_epoch_versions_match_stat_timespecs() {
        for (age, parts) in [(1000, (-1, 0)), (1250, (-2, 750_000_000))] {
            let time = UNIX_EPOCH - Duration::from_millis(age);
            assert_eq!(time_parts(time), parts);
            assert_eq!(time_from_parts(parts.0, parts.1), time);
        }
    }

    #[test]
    fn in_place_edits_survive_replacement_and_deferred_deletion() {
        let tree = tempfile::tempdir().unwrap();
        let src = tree.path().join("src");
        let dst = tree.path().join("dst");
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        let rel = Path::new("file");
        let path = dst.join(rel);
        fs::write(src.join(rel), b"replacement").unwrap();
        let mut access = LocalAccess::new(&src, false);
        let source = access.observe_entry(rel).unwrap().unwrap();
        for delete in [false, true] {
            fs::write(&path, b"old").unwrap();
            let mut engine = Engine::new(
                &mut access,
                Options {
                    delete,
                    backup: true,
                    ..Options::default()
                },
                &dst,
                Path::new(""),
            );
            assert!(engine.hold_dest_root(&dst));
            let initial = engine.observe_destination(rel).unwrap().unwrap();
            if delete {
                engine.plan_delete(rel, &path, &initial).unwrap();
            }
            // Same inode and length, reliably different mtime even on coarse filesystems.
            fs::write(&path, b"new").unwrap();
            File::open(&path)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(123456))
                .unwrap();
            if !delete {
                assert!(!engine.handle_file(rel, &path, &source, Some(&initial)));
            }
            let outcome = engine.finish();
            assert!(outcome
                .error
                .unwrap()
                .message
                .contains("destination entry changed"));
            assert_eq!(outcome.stats.entries_deleted, 0);
            assert_eq!(fs::read(&path).unwrap(), b"new");
            assert_eq!(fs::read_dir(&dst).unwrap().count(), 1);
        }
    }

    #[test]
    fn removal_requires_the_published_destination_at_the_original_path() {
        for replace_root in [false, true] {
            let tree = tempfile::tempdir().unwrap();
            let src = tree.path().join("src");
            let dst = tree.path().join("dst");
            fs::create_dir(&src).unwrap();
            fs::create_dir(&dst).unwrap();
            let rel = Path::new("file");
            let path = dst.join(rel);
            fs::write(src.join(rel), b"same").unwrap();
            let mut access = LocalAccess::new(&src, false);
            let source = access.observe_entry(rel).unwrap().unwrap();
            let mut engine = Engine::new(
                &mut access,
                Options {
                    remove_source_files: true,
                    ..Options::default()
                },
                &dst,
                Path::new(""),
            );
            assert!(engine.hold_dest_root(&dst));
            assert!(engine.handle_file(rel, &path, &source, None));
            let modified = path.metadata().unwrap().modified().unwrap();
            if replace_root {
                fs::rename(&dst, tree.path().join("published")).unwrap();
                fs::create_dir(&dst).unwrap();
            } else {
                fs::rename(&path, dst.join("published")).unwrap();
            }
            fs::write(&path, b"same").unwrap();
            File::open(&path).unwrap().set_modified(modified).unwrap();
            let outcome = engine.finish();
            assert!(outcome
                .error
                .unwrap()
                .message
                .contains("destination changed"));
            assert_eq!(outcome.stats.sources_removed, 0);
            assert_eq!(fs::read(src.join(rel)).unwrap(), b"same");
        }
    }

    #[test]
    fn removal_refuses_replaced_name_even_with_identical_bytes_and_time() {
        let dir = std::env::temp_dir().join(format!("sy-replaced-source-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let root = open_root_fd(&dir).unwrap();
        let rel = Path::new("file");
        let path = dir.join(rel);
        fs::write(&path, b"old").unwrap();
        let observed = observe_entry_fd(&root, rel, false, false).unwrap().unwrap();
        let stamp = SourceStamp::capture(&observed).unwrap();
        fs::rename(&path, dir.join("original")).unwrap();
        fs::write(&path, b"old").unwrap();
        File::open(&path)
            .unwrap()
            .set_modified(observed.modified())
            .unwrap();
        let error =
            remove_rel_entry(&root, rel, &stamp, *blake3::hash(b"old").as_bytes()).unwrap_err();
        assert!(error.message.contains("source changed"));
        assert!(path.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn local_access_refuses_intermediate_symlink() {
        let root = std::env::temp_dir().join(format!("sy-fd-confinement-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let real = root.join("real");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("file.txt"), "data").unwrap();
        std::os::unix::fs::symlink(&real, root.join("link")).unwrap();
        let mut access = LocalAccess::new(&root, false);
        assert!(access.list_dir(Path::new("link")).is_err());
        let entries = access.list_dir(Path::new("real")).unwrap();
        let observed = entries
            .iter()
            .find(|entry| entry.name == "file.txt")
            .unwrap()
            .clone();
        assert!(access
            .open_file(Path::new("link/file.txt"), &observed)
            .is_err());
        assert!(access.read_link(Path::new("link/file.txt")).is_err());
        assert!(list_immediate(&root, Path::new("../"), false, false).is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
