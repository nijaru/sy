//! Disk-backed preorder traversal. No inactive directory keeps an FD, name
//! vector, matcher stack, or run reader. The one current path is also the
//! lexical ignore ancestry; following a link must never change that ancestry.
use super::{engine_entry, entry_metadata, LocalScanError};
use crate::engine::domain::Entry;
use crate::engine::ignore_scope::SourceIgnoreScope;
use crate::engine::reconcile::BoxError;
use crate::engine::scan::ScanRequest;
use crate::engine::scan_sort::{NameSpool, SortBudget};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(unix)]
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};

#[cfg(test)]
#[path = "traversal_tests.rs"]
mod tests;

type Sender = tokio::sync::mpsc::Sender<Result<Entry, BoxError>>;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity(u64, u64);

#[cfg(unix)]
fn identity(metadata: &std::fs::Metadata) -> io::Result<Identity> {
    Ok(Identity(metadata.dev(), metadata.ino()))
}

fn path_identity(path: &Path, metadata: &std::fs::Metadata, follow: bool) -> io::Result<Identity> {
    #[cfg(unix)]
    {
        let _ = (path, follow);
        identity(metadata)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        let _ = metadata;
        // No-follow scans identify the reparse point itself, including dangling
        // links. Followed scans must use target IDs for ancestor cycle checks.
        let flags = FILE_FLAG_BACKUP_SEMANTICS
            | if follow {
                0
            } else {
                FILE_FLAG_OPEN_REPARSE_POINT
            };
        let file = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(flags)
            .open(path)?;
        windows_identity(&file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, metadata, follow);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "local scan identities unsupported",
        ))
    }
}

#[cfg(windows)]
fn windows_identity(file: &File) -> io::Result<Identity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut information = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: file owns a live handle; information fits the Win32 output type.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), information.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful GetFileInformationByHandle initialized the output.
    let information = unsafe { information.assume_init() };
    Ok(Identity(
        u64::from(information.dwVolumeSerialNumber),
        u64::from(information.nFileIndexHigh) << 32 | u64::from(information.nFileIndexLow),
    ))
}

use crate::engine::scan_sort::stack::{Frame, Stack};

struct Directory {
    file: File,
    #[cfg(not(unix))]
    path: PathBuf,
}
impl Directory {
    fn held(rooted: &crate::rooted_fs::RootedFs) -> io::Result<Self> {
        Ok(Self {
            file: rooted.clone_root_directory_blocking()?,
            #[cfg(not(unix))]
            path: rooted.root_path().to_path_buf(),
        })
    }

    fn root(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            Ok(Self {
                file: std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
                    .open(path)?,
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            Ok(Self {
                // FILE_FLAG_BACKUP_SEMANTICS permits opening directories.
                file: std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(0x02000000)
                    .open(path)?,
                path: path.to_path_buf(),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "local scan identities unsupported on this platform",
            ))
        }
    }
    fn scratch_parent(&self) -> io::Result<PathBuf> {
        let parent = tempfile::env::temp_dir();
        #[cfg(unix)]
        crate::engine::scan_sort::validate_scratch_root(&self.file, &parent)?;
        #[cfg(windows)]
        {
            let root_identity = self.identity()?;
            let mut ancestor = std::fs::canonicalize(&parent)?;
            loop {
                if Directory::root(&ancestor)?.identity()? == root_identity {
                    return Err(crate::engine::scan_sort::unsafe_scratch());
                }
                if !ancestor.pop() {
                    break;
                }
            }
        }
        #[cfg(not(any(unix, windows)))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "scratch validation unsupported",
        ));
        Ok(parent)
    }
    fn child(&self, name: &OsStr, follow: bool) -> io::Result<Self> {
        #[cfg(unix)]
        {
            let name = std::ffi::CString::new(name.as_bytes()).map_err(io::Error::other)?;
            let flags = libc::O_RDONLY
                | libc::O_DIRECTORY
                | libc::O_CLOEXEC
                | if follow { 0 } else { libc::O_NOFOLLOW };
            // SAFETY: self owns a live directory FD; name is one NUL-terminated
            // component. Success returns a fresh FD exclusively owned below.
            let fd = unsafe { libc::openat(self.file.as_raw_fd(), name.as_ptr(), flags) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: successful openat returned a fresh owned descriptor.
            Ok(Self {
                file: unsafe { File::from_raw_fd(fd) },
            })
        }
        #[cfg(not(unix))]
        {
            let path = self.path.join(name);
            if !follow && std::fs::symlink_metadata(&path)?.file_type().is_symlink() {
                return Err(io::Error::other("local scan directory replaced by a link"));
            }
            Self::root(&path)
        }
    }
    fn identity(&self) -> io::Result<Identity> {
        #[cfg(unix)]
        {
            identity(&self.file.metadata()?)
        }
        #[cfg(windows)]
        {
            windows_identity(&self.file)
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "local scan identities unsupported on this platform",
            ))
        }
    }
    fn names(&self) -> io::Result<impl Iterator<Item = io::Result<OsString>>> {
        #[cfg(unix)]
        {
            DirectoryStream::open(self.file.as_raw_fd())
        }
        #[cfg(not(unix))]
        {
            Ok(std::fs::read_dir(&self.path)?.map(|entry| entry.map(|entry| entry.file_name())))
        }
    }
}

fn reopen(
    root: &Path,
    relative: &Path,
    follow: bool,
    stack: &mut Stack,
    rooted: Option<&crate::rooted_fs::RootedFs>,
) -> Result<Directory, LocalScanError> {
    let frame = stack.read(0)?;
    let mut directory = rooted.map_or_else(|| Directory::root(root), Directory::held)?;
    if directory.identity()? != Identity(frame.device, frame.inode) {
        return Err(LocalScanError::DirectoryChanged(root.to_path_buf()));
    }
    for (index, component) in relative.components().enumerate() {
        let frame = stack.read(index + 1)?;
        directory = directory.child(component.as_os_str(), follow)?;
        // Check EVERY ancestor: moving the original leaf under a substituted
        // parent must not allow resuming an old continuation in a new tree.
        if directory.identity()? != Identity(frame.device, frame.inode) {
            return Err(LocalScanError::DirectoryChanged(root.join(relative)));
        }
    }
    Ok(directory)
}

fn prepare(directory: &Directory, spool: &mut NameSpool, sender: &Sender) -> io::Result<Frame> {
    let identity = directory.identity()?;
    let names = directory.names()?;
    let run = spool.sort(names, || sender.is_closed())?;
    Ok(Frame {
        run,
        device: identity.0,
        inode: identity.1,
    })
}

struct Scratch {
    path: PathBuf,
    identity: Identity,
}
impl Scratch {
    fn new(path: &Path) -> io::Result<Self> {
        Ok(Self {
            path: path.to_path_buf(),
            identity: path_identity(path, &std::fs::metadata(path)?, false)?,
        })
    }
    fn matches(&self, path: &Path, metadata: &std::fs::Metadata, follow: bool) -> io::Result<bool> {
        // Identity also excludes followed aliases of our scratch directory.
        // Path excludes the owned name even if cleanup/removal races inspection.
        Ok(path == self.path || path_identity(path, metadata, follow)? == self.identity)
    }
}

pub(super) fn validate_scratch_location(root: &Path) -> io::Result<()> {
    Directory::root(root)?.scratch_parent().map(|_| ())
}

/// A selected observation never enumerates the operational parent. Keep the
/// parent handle alive and validate its pathname binding around stat/readlink,
/// just as tree traversal validates reopened ancestors.
pub(super) fn selected_leaf(
    root: &Path,
    relative: &crate::engine::domain::RelativePath,
    request: ScanRequest,
    missing_allowed: bool,
    sender: &Sender,
) -> Result<(), LocalScanError> {
    selected_leaf_with_root(
        root,
        relative,
        request,
        missing_allowed,
        sender,
        SourceIgnoreScope::new(root, request.respect_gitignore),
        None,
    )
}

pub(super) fn selected_leaf_rooted(
    rooted: &crate::rooted_fs::RootedFs,
    relative: &crate::engine::domain::RelativePath,
    request: ScanRequest,
    missing_allowed: bool,
    sender: &Sender,
) -> Result<(), LocalScanError> {
    selected_leaf_with_root(
        rooted.root_path(),
        relative,
        request,
        missing_allowed,
        sender,
        SourceIgnoreScope::with_rooted_authority(rooted.clone(), request.respect_gitignore),
        Some(rooted),
    )
}

fn selected_leaf_with_root(
    root: &Path,
    relative: &crate::engine::domain::RelativePath,
    request: ScanRequest,
    missing_allowed: bool,
    sender: &Sender,
    mut scope: SourceIgnoreScope,
    rooted: Option<&crate::rooted_fs::RootedFs>,
) -> Result<(), LocalScanError> {
    if relative.as_path().components().count() != 1 {
        return Err(LocalScanError::OutsideRoot {
            path: relative.as_path().to_path_buf(),
        });
    }
    let directory = match rooted.map_or_else(|| Directory::root(root), Directory::held) {
        Ok(directory) => directory,
        Err(error) if missing_allowed && error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let expected = directory.identity()?;
    let absolute = root.join(relative.as_path());
    #[cfg(unix)]
    if let Some(rooted) = rooted {
        let metadata = rooted
            .source_scan_metadata_blocking(relative, request.follow_symlinks)
            .map_err(io::Error::other)?;
        if (request.include_git_dir || relative.as_path() != Path::new(".git"))
            && (missing_allowed || !scope.source_match(relative.as_path(), metadata.is_dir)?)
        {
            if metadata.is_dir && !missing_allowed {
                return Err(LocalScanError::Walk(io::Error::other(
                    "selected leaf is a directory; a tree scope is required",
                )));
            }
            let entry = rooted
                .source_entry_metadata_blocking(relative, request)
                .map_err(io::Error::other)?;
            let _ = sender.blocking_send(Ok(entry));
        }
        return Ok(());
    }
    let metadata = match entry_metadata(&absolute, request) {
        Ok(metadata) => Some(metadata),
        Err(LocalScanError::Metadata { source, .. })
            if missing_allowed && source.kind() == io::ErrorKind::NotFound =>
        {
            None
        }
        Err(error) => return Err(error),
    };
    let entry = match metadata {
        Some(metadata) => {
            if (!request.include_git_dir && relative.as_path() == Path::new(".git"))
                || (!missing_allowed
                    && scope.source_match(relative.as_path(), metadata.is_dir())?)
            {
                None
            } else {
                Some(engine_entry(root, &absolute, &metadata, request)?)
            }
        }
        None => None,
    };
    if Directory::root(root)?.identity()? != expected {
        return Err(LocalScanError::DirectoryChanged(root.to_path_buf()));
    }
    if let Some(entry) = entry {
        // A directory requires a complete descendant view for transitions;
        // selected leaves must not silently authorize recursive replacement.
        if entry.is_directory() && !missing_allowed {
            return Err(LocalScanError::Walk(io::Error::other(
                "selected leaf is a directory; a tree scope is required",
            )));
        }
        let _ = sender.blocking_send(Ok(entry));
    }
    Ok(())
}

pub(super) fn walk_tree(
    root: &Path,
    request: ScanRequest,
    sender: &Sender,
    budget: SortBudget,
) -> Result<(), LocalScanError> {
    walk_tree_with_root(
        root,
        request,
        sender,
        budget,
        Directory::root(root)?,
        SourceIgnoreScope::new(root, request.respect_gitignore),
        None,
        &crate::filter::FilterEngine::new(),
    )
}

pub(super) fn walk_tree_rooted(
    rooted: &crate::rooted_fs::RootedFs,
    request: ScanRequest,
    sender: &Sender,
    budget: SortBudget,
    filter: &crate::filter::FilterEngine,
) -> Result<(), LocalScanError> {
    walk_tree_with_root(
        rooted.root_path(),
        request,
        sender,
        budget,
        Directory::held(rooted)?,
        SourceIgnoreScope::with_rooted_authority(rooted.clone(), request.respect_gitignore),
        Some(rooted),
        filter,
    )
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // libc mode widths vary by platform.
fn mode_kind(mode: u32) -> (bool, bool) {
    let kind = mode & libc::S_IFMT as u32;
    (
        kind == libc::S_IFDIR as u32,
        ![
            libc::S_IFREG as u32,
            libc::S_IFLNK as u32,
            libc::S_IFDIR as u32,
        ]
        .contains(&kind),
    )
}

#[allow(clippy::too_many_arguments)]
fn walk_tree_with_root(
    root: &Path,
    request: ScanRequest,
    sender: &Sender,
    budget: SortBudget,
    mut directory: Directory,
    mut scope: SourceIgnoreScope,
    rooted: Option<&crate::rooted_fs::RootedFs>,
    filter: &crate::filter::FilterEngine,
) -> Result<(), LocalScanError> {
    scope.prepare_source()?;
    if request.max_depth == Some(0) {
        return Ok(());
    }
    let scratch_parent = directory.scratch_parent()?;
    let mut spool = NameSpool::new_in(budget, &scratch_parent)?;
    #[cfg(unix)]
    // Any rooted no-follow scan can observe names through the directory it
    // already holds. Recheck its ancestry on exhaustion and resume. This
    // does not change the authority used for subsequent reads or removal.
    let direct = rooted.filter(|_| !request.follow_symlinks);
    #[cfg(not(unix))]
    let direct: Option<&crate::rooted_fs::RootedFs> = None;
    if direct.is_some() {
        spool.keep_small_runs_resident();
    }
    let mut stack = Stack::new(spool.health())?;
    let scratch = Scratch::new(spool.scratch_path())?;
    let mut path = PathBuf::new();
    let mut depth = 0;
    let mut frame = prepare(&directory, &mut spool, sender)?;
    let mut dir_has_rules = scope.directory_has_rules(&path)?;
    stack.write(0, frame)?;
    #[cfg(unix)]
    let mut prefetch = crate::engine::scan_prefetch::Prefetch::new(
        budget,
        direct.is_some()
            && !request.respect_gitignore
            && request.max_depth.is_none_or(|limit| limit > 1),
    );
    // After a descent, resume the parent sequentially. Discarding prefetch
    // can therefore repeat at most one batch per directory, never one per child.
    #[cfg(unix)]
    let mut prefetch_current = true;
    let mut names = spool.open(frame.run)?;
    let result = (|| {
        while !sender.is_closed() {
            // SOURCE continuations reopen through the held root, no-follow.
            // Unbound lexical scanning remains a separate legacy contract.
            if direct.is_none() {
                drop(reopen(
                    root,
                    &path,
                    request.follow_symlinks && rooted.is_none(),
                    &mut stack,
                    rooted,
                )?);
            }
            #[cfg(unix)]
            let next = prefetch.next(
                &mut names,
                &directory.file,
                depth > 0 && prefetch_current,
                || sender.is_closed(),
            )?;
            #[cfg(not(unix))]
            let next = names.next()?.map(|name| (name, ()));
            let Some((name, _prefetched)) = next else {
                stack.check_top(depth)?;
                #[cfg(unix)]
                if let Some(direct_root) = direct {
                    let exhausted = reopen(root, &path, false, &mut stack, Some(direct_root))
                        .and_then(|current| {
                            if directory.identity()? != Identity(frame.device, frame.inode)
                                || current.identity()? != Identity(frame.device, frame.inode)
                            {
                                return Err(LocalScanError::DirectoryChanged(root.join(&path)));
                            }
                            Ok(())
                        });
                    if let Err(error) = exhausted {
                        let race = match error {
                            LocalScanError::DirectoryChanged(_) => true,
                            LocalScanError::Walk(ref io)
                                if matches!(
                                    io.raw_os_error(),
                                    Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                                ) =>
                            {
                                true
                            }
                            _ => false,
                        };
                        if race {
                            let relative =
                                crate::engine::domain::RelativePath::new(path.clone()).ok();
                            let err = match relative {
                                Some(ref rel) => direct_root.changed_source_read(rel),
                                None => crate::rooted_fs::RootedFsError::SourceBindingChanged(
                                    path.clone(),
                                ),
                            };
                            return Err(io::Error::other(err).into());
                        }
                        return Err(error);
                    }
                } else {
                    drop(reopen(
                        root,
                        &path,
                        request.follow_symlinks && rooted.is_none(),
                        &mut stack,
                        rooted,
                    )?);
                }
                drop(names);
                spool.remove(frame.run)?;
                if depth == 0 {
                    return Ok(());
                }
                depth -= 1;
                path.pop();
                stack.truncate(depth + 1)?;
                drop(directory);
                directory = reopen(
                    root,
                    &path,
                    request.follow_symlinks && rooted.is_none(),
                    &mut stack,
                    rooted,
                )?;
                frame = stack.read(depth)?;
                dir_has_rules = scope.directory_has_rules(&path)?;
                #[cfg(unix)]
                prefetch.reset();
                #[cfg(unix)]
                {
                    prefetch_current = false;
                }
                names = spool.open(frame.run)?;
                continue;
            };
            let relative = path.join(&name);
            let absolute = root.join(&relative);
            let selected = crate::engine::domain::RelativePath::new(relative.clone())
                .map_err(io::Error::other)?;
            // SOURCE metadata uses native no-follow ancestry, even when the
            // configured spelling races. Unbound scanners retain their legacy
            // lexical contract; they are not SOURCE confinement authority.
            #[cfg(unix)]
            let direct_stat = direct
                .map(|rooted| match _prefetched {
                    Some(stat) => stat.map_err(crate::rooted_fs::RootedFsError::from),
                    None => rooted.direct_tree_stat_blocking(&directory.file, &name, &selected),
                })
                .transpose()
                .map_err(io::Error::other)?;
            #[cfg(unix)]
            let direct_kind = direct_stat.as_ref().map(|stat| {
                #[allow(clippy::unnecessary_cast)] // libc mode widths vary by platform.
                mode_kind(stat.st_mode as u32)
            });
            #[cfg(not(unix))]
            let direct_kind = None;
            let ((is_directory, is_special), is_symlink, metadata) = if let Some(kind) = direct_kind
            {
                #[cfg(unix)]
                let symlink = direct_stat
                    .as_ref()
                    .is_some_and(|stat| stat.st_mode & libc::S_IFMT == libc::S_IFLNK);
                #[cfg(not(unix))]
                let symlink = false;
                (kind, symlink, None)
            } else if let Some(rooted) = rooted {
                let metadata = rooted
                    .source_scan_metadata_blocking(&selected, request.follow_symlinks)
                    .map_err(io::Error::other)?;
                #[cfg(unix)]
                let kind = mode_kind(metadata.mode);
                #[cfg(not(unix))]
                let kind = (metadata.is_dir, false);
                (kind, metadata.is_symlink, None)
            } else {
                let metadata = entry_metadata(&absolute, request)?;
                if scratch.matches(&absolute, &metadata, request.follow_symlinks)? {
                    continue;
                }
                if request.follow_symlinks && metadata.is_dir() {
                    let id = path_identity(&absolute, &metadata, true)?;
                    if stack.contains(depth, (id.0, id.1))? {
                        return Err(LocalScanError::SymlinkLoop(absolute));
                    }
                }
                let kind = (
                    metadata.is_dir(),
                    !(metadata.is_file() || metadata.is_dir() || metadata.is_symlink()),
                );
                (kind, metadata.is_symlink(), Some(metadata))
            };
            if (!request.include_git_dir && name == ".git")
                || (dir_has_rules && scope.source_match(&relative, is_directory)?)
            {
                if rooted.is_some() {
                    use crate::engine::domain::EntryKind;
                    let kind = if is_directory {
                        EntryKind::Directory
                    } else if is_symlink {
                        EntryKind::Symlink
                    } else {
                        EntryKind::File
                    };
                    if sender
                        .blocking_send(Ok(Entry::protected(selected, kind)))
                        .is_err()
                    {
                        return Ok(());
                    }
                }
                continue;
            }
            let excluded = filter.should_exclude(&relative, is_directory);
            if excluded && is_special {
                // This non-directory marker carries only the name. The same
                // filter rejects it during planning, while reconciliation
                // can still protect a differently typed OLD at this address.
                use crate::engine::domain::{Entry, Timestamp};
                if sender
                    .blocking_send(Ok(Entry::file(selected, 0, Timestamp::UNIX_EPOCH)))
                    .is_err()
                {
                    return Ok(());
                }
                continue;
            }
            let entry = match rooted {
                Some(rooted) => {
                    #[cfg(unix)]
                    if let Some(stat) = direct_stat {
                        crate::rooted_fs::RootedFs::source_entry_from_scan_stat(
                            directory.file.as_raw_fd(),
                            &name,
                            &selected,
                            request,
                            stat,
                        )
                        .map_err(io::Error::other)?
                    } else {
                        rooted
                            .source_entry_metadata_blocking(&selected, request)
                            .map_err(io::Error::other)?
                    }
                    #[cfg(not(unix))]
                    rooted
                        .source_entry_metadata_blocking(&selected, request)
                        .map_err(io::Error::other)?
                }
                None => engine_entry(
                    root,
                    &absolute,
                    metadata
                        .as_ref()
                        .ok_or_else(|| io::Error::other("unbound metadata missing"))?,
                    request,
                )?,
            };
            // Send the excluded directory itself so an OLD of any kind at
            // this address remains source-backed during reconciliation.
            let child = if is_directory
                && !excluded
                && request.max_depth.is_none_or(|limit| depth + 1 < limit)
            {
                let child = directory.child(&name, request.follow_symlinks && rooted.is_none())?;
                let child_identity = child.identity()?;
                #[cfg(unix)]
                if let Some(stat) = direct_stat {
                    #[allow(clippy::unnecessary_cast)] // libc field widths vary by platform.
                    let expected = Identity(stat.st_dev as u64, stat.st_ino as u64);
                    if child_identity != expected {
                        return Err(io::Error::other(
                            direct
                                .map(|rooted| rooted.changed_source_read(&selected))
                                .unwrap_or_else(|| {
                                    crate::rooted_fs::RootedFsError::SourceBindingChanged(relative)
                                }),
                        )
                        .into());
                    }
                }
                if metadata
                    .as_ref()
                    .map(|metadata| path_identity(&absolute, metadata, request.follow_symlinks))
                    .transpose()?
                    .is_some_and(|expected| child_identity != expected)
                {
                    return Err(LocalScanError::DirectoryChanged(absolute));
                }
                Some(child)
            } else {
                None
            };
            if sender.blocking_send(Ok(entry)).is_err() {
                return Ok(());
            }
            if let Some(child) = child {
                #[cfg(unix)]
                {
                    frame.run = prefetch.cursor(&names);
                }
                #[cfg(not(unix))]
                {
                    frame.run = names.cursor();
                }
                stack.write(depth, frame)?;
                drop(names);
                directory = child;
                path = relative;
                depth += 1;
                frame = prepare(&directory, &mut spool, sender)?;
                dir_has_rules = scope.directory_has_rules(&path)?;
                stack.write(depth, frame)?;
                #[cfg(unix)]
                prefetch.reset();
                #[cfg(unix)]
                {
                    prefetch_current = true;
                }
                names = spool.open(frame.run)?;
            }
        }
        Ok(())
    })();
    // Cleanup is explicit and fallible on successful completion AND errors /
    // cancellation. RAII remains the last resort if the process panics.
    #[cfg(unix)]
    drop(prefetch);
    drop(stack);
    let spool_cleanup = spool.close();
    let cleanup = spool_cleanup;
    if let Err(source) = cleanup {
        return Err(LocalScanError::Cleanup {
            operation: result.err().map(Box::new),
            source,
        });
    }
    result
}

#[cfg(unix)]
use crate::fs_util::directory_stream::DirectoryStream;
