use super::RootedFs;
use crate::endpoint::local_identity::{metadata_identity, stat_identity, FileIdentity};
use crate::engine::domain::{Entry, EntryIdentity, EntryKind, RelativePath, Timestamp};
use crate::engine::reconcile::{BoxError, EntryStream};
use crate::engine::scan::ScanRequest;
use crate::engine::scan::SpecialFile;
use crate::protocol::SpecialKind;

fn special_kind(stat: &libc::stat) -> Option<SpecialKind> {
    Some(match stat.st_mode & libc::S_IFMT {
        libc::S_IFREG | libc::S_IFDIR | libc::S_IFLNK => return None,
        libc::S_IFIFO => SpecialKind::Fifo,
        libc::S_IFSOCK => SpecialKind::Socket,
        libc::S_IFBLK => SpecialKind::BlockDevice,
        libc::S_IFCHR => SpecialKind::CharDevice,
        _ => SpecialKind::Other,
    })
}

use crate::engine::scan_sort::{NameSpool, SortBudget};
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const CHANNEL_CAPACITY: usize = 256;
const MAX_SYMLINK_TARGET_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub(crate) enum RootedScanError {
    #[error("gitignore-aware scanning is not yet supported by the descriptor-rooted scanner")]
    GitignoreUnsupported,

    #[error("failed to read source selection policy: {0}")]
    SourceIgnore(#[source] io::Error),

    #[error("failed to spool ordered scan: {0}")]
    Scratch(#[source] io::Error),

    #[error("descriptor-rooted scan directory changed: {0}")]
    DirectoryChanged(PathBuf),

    #[error("descriptor-rooted scan path exceeds wire bounds: {0}")]
    PathLimit(PathBuf),

    #[error("failed to enumerate descriptor-rooted directory: {0}")]
    ReadDirectory(#[source] io::Error),

    #[error("failed to inspect descriptor-rooted entry {path}: {source}")]
    Metadata {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to read descriptor-rooted symlink {path}: {source}")]
    SymlinkTarget {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("unsupported special filesystem entry: {0}")]
    UnsupportedFileType(PathBuf),

    #[error("descriptor-rooted scan observed an unstable symlink: {0}")]
    UnstableSymlink(PathBuf),

    #[error("descriptor-rooted scan entry changed: {0}")]
    EntryChanged(PathBuf),

    #[error("descriptor-rooted scan path is invalid: {0}")]
    InvalidRelativePath(PathBuf),

    #[error("descriptor-rooted entry size is negative: {0}")]
    NegativeSize(PathBuf),

    #[error("descriptor-rooted timestamp is invalid for {0}")]
    InvalidTimestamp(PathBuf),

    #[error("descriptor-rooted symlink metadata is unsupported on this Unix platform")]
    UnsupportedPlatform,

    #[error("descriptor-rooted entry validation failed: {0}")]
    Consumer(#[source] BoxError),
}

impl RootedFs {
    /// Produce a strictly ordered metadata stream rooted at the directory inode
    /// pinned by this `RootedFs`. The root pathname is never consulted.
    pub(crate) fn entry_stream(&self, request: ScanRequest) -> EntryStream {
        let rooted = self.clone();
        EntryStream::spawn_blocking(CHANNEL_CAPACITY, move |sender| {
            destination_scan_worker(rooted, request, sender, None)
        })
    }

    pub(crate) fn protected_entry_stream(
        &self,
        request: ScanRequest,
        filter: crate::filter::FilterEngine,
    ) -> EntryStream {
        let rooted = self.clone();
        EntryStream::spawn_blocking(CHANNEL_CAPACITY, move |sender| {
            destination_scan_worker(rooted, request, sender, Some(&filter))
        })
    }

    pub(crate) fn source_entry_stream(&self, request: ScanRequest) -> EntryStream {
        use futures::StreamExt;
        // Leave room for one group on each side of the channel. Ship the
        // first entry immediately and keep reporting progress on slow walks.
        const GROUP: usize = 64;
        const MAX_WAIT: std::time::Duration = std::time::Duration::from_millis(10);
        self.mark_source_session();
        let rooted = self.clone();
        let (sender, receiver) = tokio::sync::mpsc::channel(CHANNEL_CAPACITY / GROUP - 2);
        let worker = tokio::task::spawn_blocking(move || {
            let mut scope = crate::engine::ignore_scope::SourceIgnoreScope::with_remote_authority(
                rooted.clone(),
                request.respect_gitignore,
            );
            scope.prepare_source()?;
            if request.max_depth == Some(0) {
                return Ok(());
            }
            let mut pending = Vec::new();
            let mut last_sent: Option<std::time::Instant> = None;
            let result = walk_tree_with(
                &rooted,
                request,
                SortBudget::default(),
                Some(&mut scope),
                None,
                || sender.is_closed(),
                |entry| {
                    pending.push(entry);
                    if pending.len() == GROUP || last_sent.is_none_or(|t| t.elapsed() >= MAX_WAIT) {
                        let sent = sender.blocking_send(std::mem::take(&mut pending)).is_ok();
                        last_sent = Some(std::time::Instant::now());
                        return Ok(sent);
                    }
                    Ok(true)
                },
            );
            if !pending.is_empty() {
                let _ = sender.blocking_send(pending);
            }
            match result {
                Err(RootedScanError::Scratch(error))
                    if sender.is_closed() && error.kind() == io::ErrorKind::Interrupted =>
                {
                    Ok(())
                }
                other => other.map_err(|error| Box::new(error) as BoxError),
            }
        });
        let groups = futures::stream::unfold(receiver, |mut receiver| async move {
            receiver.recv().await.map(|entries| (entries, receiver))
        });
        EntryStream::from_worker(groups.flat_map(futures::stream::iter), worker)
    }

    pub(crate) fn selected_source_entry_stream(
        &self,
        path: RelativePath,
        request: ScanRequest,
    ) -> EntryStream {
        self.mark_source_session();
        self.selected_entry_stream_with_policy(path, request, true)
    }

    /// Inspect exactly one physical name beneath the held destination root.
    /// No sibling enumeration or descent into a selected directory is allowed.
    pub(crate) fn selected_entry_stream(
        &self,
        path: RelativePath,
        request: ScanRequest,
    ) -> EntryStream {
        self.selected_entry_stream_with_policy(path, request, false)
    }

    fn selected_entry_stream_with_policy(
        &self,
        path: RelativePath,
        request: ScanRequest,
        source: bool,
    ) -> EntryStream {
        let rooted = self.clone();
        EntryStream::spawn_blocking(1, move |sender| {
            let result = (|| {
                if request.respect_gitignore && !source {
                    return Err(Box::new(RootedScanError::GitignoreUnsupported) as BoxError);
                }
                let mut scope = source.then(|| {
                    crate::engine::ignore_scope::SourceIgnoreScope::with_remote_authority(
                        rooted.clone(),
                        request.respect_gitignore,
                    )
                });
                if let Some(scope) = &mut scope {
                    scope.prepare_source()?;
                }
                let name = path
                    .as_path()
                    .file_name()
                    .filter(|_| path.as_path().components().count() == 1)
                    .ok_or_else(|| {
                        Box::new(RootedScanError::InvalidRelativePath(
                            path.as_path().to_path_buf(),
                        )) as BoxError
                    })?;
                validate_path_bound(path.as_path())?;
                // Only a missing initial name is an empty observation. An error
                // after lstat (including disappearance during inspection) is a scan race.
                let stat = match lstat_at(rooted.root_fd.as_raw_fd(), name, path.as_path()) {
                    Err(RootedScanError::Metadata { source, .. })
                        if source.kind() == io::ErrorKind::NotFound =>
                    {
                        return Ok(())
                    }
                    Err(error) => return Err(Box::new(error)),
                    Ok(stat) => stat,
                };
                if let Some(scope) = &mut scope {
                    if (!request.include_git_dir && name == OsStr::new(".git"))
                        || scope.source_match(
                            path.as_path(),
                            stat.st_mode & libc::S_IFMT == libc::S_IFDIR,
                        )?
                    {
                        return Ok(());
                    }
                }
                if source {
                    if let Some(kind) = special_kind(&stat) {
                        let _ = sender.blocking_send(Err(Box::new(SpecialFile { path, kind })));
                        return Ok(());
                    }
                }
                if source && request.follow_symlinks {
                    let entry = rooted.source_entry_metadata_blocking(&path, request)?;
                    let _ = sender.blocking_send(Ok(entry));
                    return Ok(());
                }
                let mut inspected =
                    inspect_entry(rooted.root_fd.as_raw_fd(), name, &path, request, stat)?;
                if source && request.metadata.identity {
                    inspected.entry.identity = crate::endpoint::source_identity::stat_identity(
                        &stat,
                        inspected.entry.kind,
                    );
                }
                let _ = sender.blocking_send(Ok(inspected.entry));
                Ok(())
            })();
            result
        })
    }
}

fn destination_scan_worker(
    rooted: RootedFs,
    request: ScanRequest,
    sender: tokio::sync::mpsc::Sender<Result<Entry, BoxError>>,
    protected: Option<&crate::filter::FilterEngine>,
) -> Result<(), BoxError> {
    if request.respect_gitignore {
        return Err(Box::new(RootedScanError::GitignoreUnsupported));
    }
    if request.max_depth == Some(0) {
        return Ok(());
    }
    match walk_tree(
        &rooted,
        request,
        &sender,
        SortBudget::default(),
        None,
        protected,
    ) {
        Ok(()) => Ok(()),
        Err(RootedScanError::Scratch(error))
            if sender.is_closed() && error.kind() == io::ErrorKind::Interrupted =>
        {
            Ok(())
        }
        Err(error) => Err(Box::new(error)),
    }
}

use crate::engine::scan_sort::stack::{Frame as Continuation, Stack as Continuations};

fn directory_identity(directory: &OwnedFd, path: &Path) -> Result<(u64, u64), RootedScanError> {
    let metadata =
        File::from(
            directory
                .try_clone()
                .map_err(|source| RootedScanError::Metadata {
                    path: path.to_path_buf(),
                    source,
                })?,
        )
        .metadata()
        .map_err(|source| RootedScanError::Metadata {
            path: path.to_path_buf(),
            source,
        })?;
    Ok((metadata.dev(), metadata.ino()))
}

fn check_directory(
    directory: &OwnedFd,
    path: &Path,
    expected: Continuation,
) -> Result<(), RootedScanError> {
    if directory_identity(directory, path)? != (expected.device, expected.inode) {
        return Err(RootedScanError::DirectoryChanged(path.to_path_buf()));
    }
    Ok(())
}

fn reopen_directory(
    rooted: &RootedFs,
    path: &Path,
    stack: &mut Continuations,
) -> Result<OwnedFd, RootedScanError> {
    let mut directory = rooted
        .root_fd
        .try_clone()
        .map_err(RootedScanError::ReadDirectory)?;
    check_directory(
        &directory,
        Path::new(""),
        stack.read(0).map_err(RootedScanError::Scratch)?,
    )?;
    // Reopen from the held root, one no-follow component at a time. Compare
    // EVERY ancestor, not just the leaf: a renamed directory must not resume
    // beneath a replacement parent even if its original inode was moved there.
    for (index, component) in path.components().enumerate() {
        let frame = stack.read(index + 1).map_err(RootedScanError::Scratch)?;
        directory = open_dir_at(directory.as_raw_fd(), component.as_os_str(), path)?;
        check_directory(&directory, path, frame)?;
    }
    Ok(directory)
}

fn prepare_directory(
    directory: &OwnedFd,
    path: &Path,
    spool: &mut NameSpool,
    cancelled: &impl Fn() -> bool,
    source: Option<&RootedFs>,
) -> Result<Continuation, RootedScanError> {
    let (device, inode) = directory_identity(directory, path)?;
    let names = DirectoryStream::open(directory.as_raw_fd())
        .map_err(RootedScanError::ReadDirectory)?
        .map(|name| {
            let name = name?;
            if source.is_some() {
                let relative = path.join(&name);
                validate_path_bound(&relative).map_err(io::Error::other)?;
            }
            Ok(name)
        });
    let run = spool
        .sort(names, cancelled)
        .map_err(RootedScanError::Scratch)?;
    Ok(Continuation { run, device, inode })
}

fn validate_path_bound(path: &Path) -> Result<(), RootedScanError> {
    let mut bytes = 2;
    let mut count = 0;
    for component in path.components() {
        bytes += 2 + component.as_os_str().as_bytes().len();
        count += 1;
        if bytes > crate::protocol::MAX_WIRE_PATH_BYTES
            || count > crate::protocol::MAX_WIRE_COMPONENTS
        {
            return Err(RootedScanError::PathLimit(path.to_path_buf()));
        }
    }
    Ok(())
}

fn walk_tree(
    rooted: &RootedFs,
    request: ScanRequest,
    sender: &tokio::sync::mpsc::Sender<Result<Entry, BoxError>>,
    budget: SortBudget,
    scope: Option<&mut crate::engine::ignore_scope::SourceIgnoreScope>,
    protected: Option<&crate::filter::FilterEngine>,
) -> Result<(), RootedScanError> {
    walk_tree_with(
        rooted,
        request,
        budget,
        scope,
        protected,
        || sender.is_closed(),
        |entry| Ok(sender.blocking_send(entry).is_ok()),
    )
}

/// The same bounded no-follow traversal also verifies transaction-owned trees.
/// A consumer may stop after a mismatch without starting another worker/channel.
pub(super) fn walk_tree_with(
    rooted: &RootedFs,
    request: ScanRequest,
    budget: SortBudget,
    mut scope: Option<&mut crate::engine::ignore_scope::SourceIgnoreScope>,
    protected: Option<&crate::filter::FilterEngine>,
    cancelled: impl Fn() -> bool,
    mut consume: impl FnMut(Result<Entry, BoxError>) -> Result<bool, BoxError>,
) -> Result<(), RootedScanError> {
    let scratch_parent = tempfile::env::temp_dir();
    let held_root = File::from(
        rooted
            .root_fd
            .try_clone()
            .map_err(RootedScanError::Scratch)?,
    );
    crate::engine::scan_sort::validate_scratch_root(&held_root, &scratch_parent)
        .map_err(RootedScanError::Scratch)?;
    drop(held_root);
    let mut spool = NameSpool::new_in(budget, &scratch_parent).map_err(RootedScanError::Scratch)?;
    spool.keep_small_runs_resident();
    let mut stack = Continuations::new(spool.health()).map_err(RootedScanError::Scratch)?;
    let mut directory = rooted
        .root_fd
        .try_clone()
        .map_err(RootedScanError::ReadDirectory)?;
    let mut path = PathBuf::new();
    let mut depth = 0;
    let mut frame = prepare_directory(
        &directory,
        &path,
        &mut spool,
        &cancelled,
        scope.as_ref().map(|_| rooted),
    )?;
    stack
        .write(depth, frame)
        .map_err(RootedScanError::Scratch)?;
    let mut prefetch = crate::engine::scan_prefetch::Prefetch::new(
        budget,
        !request.follow_symlinks
            && !request.respect_gitignore
            && request.max_depth.is_none_or(|limit| limit > 1),
    );
    // After a descent, resume the parent sequentially. Discarding prefetch
    // can therefore repeat at most one batch per directory, never one per child.
    let mut prefetch_current = true;
    let mut has_rules = None;
    let mut names = spool.open(frame.run).map_err(RootedScanError::Scratch)?;

    while !cancelled() {
        let Some((name, prefetched)) = prefetch
            .next(
                &mut names,
                &directory,
                depth > 0 && prefetch_current,
                &cancelled,
            )
            .map_err(RootedScanError::Scratch)?
        else {
            stack.check_top(depth).map_err(RootedScanError::Scratch)?;
            drop(reopen_directory(rooted, &path, &mut stack)?);
            drop(names);
            spool.remove(frame.run).map_err(RootedScanError::Scratch)?;
            if depth == 0 {
                drop(stack);
                spool.close().map_err(RootedScanError::Scratch)?;
                return Ok(());
            }
            depth -= 1;
            path.pop();
            has_rules = None;
            stack
                .truncate(depth + 1)
                .map_err(RootedScanError::Scratch)?;
            // Close the completed directory before reopening the parent chain.
            drop(directory);
            directory = reopen_directory(rooted, &path, &mut stack)?;
            frame = stack.read(depth).map_err(RootedScanError::Scratch)?;
            prefetch.reset();
            prefetch_current = false;
            names = spool.open(frame.run).map_err(RootedScanError::Scratch)?;
            continue;
        };
        let mut protected_artifact = false;
        if rooted.destination_namespace.is_some() && scope.is_none() {
            let name_bytes = name.as_bytes();
            let potential_artifact = name_bytes.starts_with(b".nfs")
                || name_bytes.starts_with(b".fuse_hidden")
                || (rooted.mount_policy.assume_exclusive && name_bytes.starts_with(b".sy-stage-"));
            if potential_artifact {
                let mount = RootedFs::mount_for_fd(directory.as_raw_fd())
                    .map_err(|error| RootedScanError::Scratch(io::Error::other(error)))?;
                if rooted.mount_policy.protects_name(mount, name_bytes) {
                    if protected.is_none() {
                        continue;
                    }
                    protected_artifact = true;
                }
            }
        }
        let relative_path = path.join(&name);
        validate_path_bound(&relative_path)?;
        let relative = RelativePath::new(relative_path.clone())
            .map_err(|_| RootedScanError::InvalidRelativePath(relative_path))?;
        if protected_artifact {
            // Driver-retired names can disappear between enumeration and stat.
            // The protected name alone is enough to retain its ancestors.
            if !consume(Ok(Entry::protected(relative, EntryKind::File)))
                .map_err(RootedScanError::Consumer)?
            {
                return Ok(());
            }
            continue;
        }
        let stat = match prefetched {
            Some(stat) => stat.map_err(|source| RootedScanError::Metadata {
                path: relative.as_path().to_owned(),
                source,
            })?,
            None => lstat_at(directory.as_raw_fd(), &name, relative.as_path())?,
        };
        let kind = match stat.st_mode & libc::S_IFMT {
            libc::S_IFDIR => EntryKind::Directory,
            libc::S_IFLNK => EntryKind::Symlink,
            _ => EntryKind::File,
        };
        let excluded_vcs = !request.include_git_dir && name.as_bytes() == b".git";
        if protected.is_some_and(|filter| {
            excluded_vcs || filter.should_exclude(relative.as_path(), kind == EntryKind::Directory)
        }) {
            if !consume(Ok(Entry::protected(relative, kind))).map_err(RootedScanError::Consumer)? {
                return Ok(());
            }
            continue;
        }
        if scope.is_some() {
            rooted
                .validate_source_path_blocking(&relative)
                .map_err(|error| RootedScanError::SourceIgnore(io::Error::other(error)))?;
        }
        if let Some(scope) = &mut scope {
            if !excluded_vcs && has_rules.is_none() {
                has_rules = Some(
                    scope
                        .directory_has_rules(&path)
                        .map_err(RootedScanError::SourceIgnore)?,
                );
            }
            if excluded_vcs
                || (has_rules == Some(true)
                    && scope
                        .source_match(relative.as_path(), kind == EntryKind::Directory)
                        .map_err(RootedScanError::SourceIgnore)?)
            {
                if !consume(Ok(Entry::protected(relative, kind)))
                    .map_err(RootedScanError::Consumer)?
                {
                    return Ok(());
                }
                continue;
            }
        } else if excluded_vcs {
            continue;
        }
        if scope.is_some() {
            if let Some(kind) = special_kind(&stat) {
                if !consume(Err(Box::new(SpecialFile {
                    path: relative,
                    kind,
                })))
                .map_err(RootedScanError::Consumer)?
                {
                    return Ok(());
                }
                continue;
            }
        }
        let inspected = if scope.is_some()
            && request.follow_symlinks
            && stat.st_mode & libc::S_IFMT == libc::S_IFLNK
        {
            // Following changes semantic FILE metadata, never physical DIR
            // traversal. The authenticated native reader resolves the terminal.
            let entry = rooted
                .source_entry_metadata_blocking(&relative, request)
                .map_err(|error| RootedScanError::SourceIgnore(io::Error::other(error)))?;
            InspectedEntry {
                entry,
                directory: None,
            }
        } else if scope.is_none() && stat.st_mode & libc::S_IFMT == libc::S_IFREG {
            // Destination scan just ran lstat_at above with no intervening work.
            InspectedEntry {
                entry: regular_file_entry(&stat, relative.clone(), request)?,
                directory: None,
            }
        } else {
            let mut inspected =
                inspect_entry(directory.as_raw_fd(), &name, &relative, request, stat)?;
            if scope.is_some() && request.metadata.identity {
                inspected.entry.identity =
                    crate::endpoint::source_identity::stat_identity(&stat, inspected.entry.kind);
            }
            inspected
        };
        if scope.is_none() {
            if let Some(child) = &inspected.directory {
                rooted
                    .observe_namespace_directory(relative.as_path(), child.as_raw_fd())
                    .map_err(|error| RootedScanError::Consumer(Box::new(error)))?;
            }
        }
        if !consume(Ok(inspected.entry)).map_err(RootedScanError::Consumer)? {
            return Ok(());
        }
        if request.max_depth.is_none_or(|limit| depth + 1 < limit) {
            if let Some(child) = inspected.directory {
                frame.run = prefetch.cursor(&names);
                stack
                    .write(depth, frame)
                    .map_err(RootedScanError::Scratch)?;
                drop(names);
                directory = child;
                path = relative.into_path_buf();
                has_rules = None;
                depth += 1;
                frame = prepare_directory(
                    &directory,
                    &path,
                    &mut spool,
                    &cancelled,
                    scope.as_ref().map(|_| rooted),
                )?;
                stack
                    .write(depth, frame)
                    .map_err(RootedScanError::Scratch)?;
                prefetch.reset();
                prefetch_current = true;
                names = spool.open(frame.run).map_err(RootedScanError::Scratch)?;
            }
        }
    }
    Ok(())
}

struct InspectedEntry {
    entry: Entry,
    directory: Option<OwnedFd>,
}

pub(super) fn source_metadata_entry(
    parent: RawFd,
    name: &OsStr,
    relative: &RelativePath,
    request: ScanRequest,
    stat: libc::stat,
) -> Result<Entry, RootedScanError> {
    if stat.st_mode & libc::S_IFMT == libc::S_IFDIR {
        // Omitted/pruned mode-000 directories need metadata, not a READ FD.
        let (mtime, nanos, _, _) = stat_times(&stat)?;
        let modified = Timestamp::new(mtime, nanos)
            .map_err(|_| RootedScanError::InvalidTimestamp(relative.as_path().to_path_buf()))?;
        let mut entry = Entry::directory(relative.clone(), modified);
        if request.metadata.unix_mode {
            entry.unix_mode = Some(stat_mode_u32(&stat) & 0o7777);
        }
        if request.metadata.identity {
            entry.identity =
                crate::endpoint::source_identity::stat_identity(&stat, EntryKind::Directory);
        }
        return Ok(entry);
    }
    let mut entry = inspect_entry(parent, name, relative, request, stat)?.entry;
    if request.metadata.identity {
        entry.identity = crate::endpoint::source_identity::stat_identity(&stat, entry.kind);
    }
    Ok(entry)
}

fn same_regular_stat(before: &libc::stat, after: &libc::stat) -> bool {
    before.st_dev == after.st_dev
        && before.st_ino == after.st_ino
        && before.st_size == after.st_size
        && before.st_mtime == after.st_mtime
        && before.st_mtime_nsec == after.st_mtime_nsec
        && before.st_ctime == after.st_ctime
        && before.st_ctime_nsec == after.st_ctime_nsec
        && before.st_mode == after.st_mode
        && before.st_nlink == after.st_nlink
}

fn regular_file_entry(
    stat: &libc::stat,
    relative: RelativePath,
    request: ScanRequest,
) -> Result<Entry, RootedScanError> {
    let (mtime, mtime_nsec, _, _) = stat_times(stat)?;
    let modified = Timestamp::new(mtime, mtime_nsec)
        .map_err(|_| RootedScanError::InvalidTimestamp(relative.as_path().to_path_buf()))?;
    let size = u64::try_from(stat.st_size)
        .map_err(|_| RootedScanError::NegativeSize(relative.as_path().to_path_buf()))?;
    let mut entry = Entry::file(relative.clone(), size, modified);
    if request.metadata.unix_mode {
        entry.unix_mode = Some(stat_mode_u32(stat) & 0o7777);
    }
    if request.metadata.identity {
        let identity = FileIdentity::from_stat(stat)
            .ok_or_else(|| RootedScanError::NegativeSize(relative.as_path().to_path_buf()))?;
        entry.identity = Some(identity.token(EntryKind::File));
    }
    if request.metadata.hardlink_group && stat.st_nlink > 1 {
        #[allow(clippy::unnecessary_cast)] // libc widths differ by platform.
        let group = hardlink_group(stat.st_dev as u64, stat.st_ino as u64);
        entry.hardlink_group = Some(group);
    }
    Ok(entry)
}

fn inspect_entry(
    parent: RawFd,
    name: &OsStr,
    relative: &RelativePath,
    request: ScanRequest,
    stat: libc::stat,
) -> Result<InspectedEntry, RootedScanError> {
    let file_type = stat.st_mode & libc::S_IFMT;

    if file_type == libc::S_IFDIR {
        let file = File::from(open_dir_at(parent, name, relative.as_path())?);
        let metadata = file
            .metadata()
            .map_err(|source| RootedScanError::Metadata {
                path: relative.as_path().to_path_buf(),
                source,
            })?;
        if !metadata.is_dir()
            || stat_identity(&stat, EntryKind::Directory)
                != metadata_identity(&metadata, EntryKind::Directory)
        {
            return Err(RootedScanError::EntryChanged(
                relative.as_path().to_path_buf(),
            ));
        }
        let entry = directory_entry_from_metadata(relative.clone(), &metadata, request)?;
        return Ok(InspectedEntry {
            entry,
            directory: Some(file.into()),
        });
    }

    if file_type == libc::S_IFREG {
        // Metadata discovery needs search permission on the held parent, not
        // read permission on the payload. Re-statting the name without
        // following detects type/object replacement without opening a raced
        // FIFO or device.
        let after = lstat_at(parent, name, relative.as_path())?;
        if after.st_mode & libc::S_IFMT != libc::S_IFREG || !same_regular_stat(&stat, &after) {
            return Err(RootedScanError::EntryChanged(
                relative.as_path().to_path_buf(),
            ));
        }
        return Ok(InspectedEntry {
            entry: regular_file_entry(&after, relative.clone(), request)?,
            directory: None,
        });
    }

    if file_type == libc::S_IFLNK {
        let before = symlink_snapshot(&stat, relative.as_path())?;
        let target = if request.metadata.symlink_target {
            Some(readlink_at(parent, name, relative.as_path())?)
        } else {
            None
        };
        let after_stat = lstat_at(parent, name, relative.as_path())?;
        let after = symlink_snapshot(&after_stat, relative.as_path())?;
        if before != after {
            return Err(RootedScanError::UnstableSymlink(
                relative.as_path().to_path_buf(),
            ));
        }

        let mut entry = Entry::symlink(
            relative.clone(),
            target.clone().unwrap_or_default(),
            before.modified,
        );
        entry.symlink_target = target;
        if request.metadata.unix_mode {
            entry.unix_mode = Some(before.mode & 0o7777);
        }
        if request.metadata.identity {
            entry.identity = Some(before.identity);
        }
        Ok(InspectedEntry {
            entry,
            directory: None,
        })
    } else {
        Err(RootedScanError::UnsupportedFileType(
            relative.as_path().to_path_buf(),
        ))
    }
}

fn directory_entry_from_metadata(
    relative: RelativePath,
    metadata: &std::fs::Metadata,
    request: ScanRequest,
) -> Result<Entry, RootedScanError> {
    let nanoseconds = u32::try_from(metadata.mtime_nsec())
        .map_err(|_| RootedScanError::InvalidTimestamp(relative.as_path().to_path_buf()))?;
    let modified = Timestamp::new(metadata.mtime(), nanoseconds)
        .map_err(|_| RootedScanError::InvalidTimestamp(relative.as_path().to_path_buf()))?;
    let mut entry = Entry::directory(relative, modified);
    if request.metadata.unix_mode {
        entry.unix_mode = Some(metadata.mode() & 0o7777);
    }
    if request.metadata.identity {
        entry.identity = metadata_identity(metadata, EntryKind::Directory);
    }
    Ok(entry)
}

fn hardlink_group(device: u64, inode: u64) -> EntryIdentity {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"sy-hardlink-group-v1\0");
    hasher.update(&device.to_le_bytes());
    hasher.update(&inode.to_le_bytes());
    EntryIdentity::from_bytes(*hasher.finalize().as_bytes())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SymlinkSnapshot {
    mode: u32,
    modified: Timestamp,
    identity: EntryIdentity,
}

#[cfg(target_os = "linux")]
const fn stat_mode_u32(stat: &libc::stat) -> u32 {
    stat.st_mode
}

#[cfg(target_os = "macos")]
const fn stat_mode_u32(stat: &libc::stat) -> u32 {
    stat.st_mode as u32
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const fn stat_mode_u32(stat: &libc::stat) -> u32 {
    stat.st_mode as u32
}

fn symlink_snapshot(stat: &libc::stat, path: &Path) -> Result<SymlinkSnapshot, RootedScanError> {
    if stat.st_size < 0 {
        return Err(RootedScanError::NegativeSize(path.to_path_buf()));
    }
    let (mtime, mtime_nsec, _ctime, _ctime_nsec) = stat_times(stat)?;
    let modified = Timestamp::new(mtime, mtime_nsec)
        .map_err(|_| RootedScanError::InvalidTimestamp(path.to_path_buf()))?;
    let mode = stat_mode_u32(stat);
    let identity = crate::endpoint::local_identity::stat_identity(stat, EntryKind::Symlink)
        .ok_or_else(|| RootedScanError::InvalidTimestamp(path.to_path_buf()))?;
    Ok(SymlinkSnapshot {
        mode,
        modified,
        identity,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn stat_times(stat: &libc::stat) -> Result<(i64, u32, i64, u32), RootedScanError> {
    let mtime_nsec =
        u32::try_from(stat.st_mtime_nsec).map_err(|_| RootedScanError::UnsupportedPlatform)?;
    let ctime_nsec =
        u32::try_from(stat.st_ctime_nsec).map_err(|_| RootedScanError::UnsupportedPlatform)?;
    Ok((stat.st_mtime, mtime_nsec, stat.st_ctime, ctime_nsec))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn stat_times(_stat: &libc::stat) -> Result<(i64, u32, i64, u32), RootedScanError> {
    Err(RootedScanError::UnsupportedPlatform)
}

/// Stop at the first non-dot entry; never collect a directory's children.
pub(super) fn directory_is_empty(fd: RawFd) -> Result<bool, RootedScanError> {
    match DirectoryStream::open(fd)
        .map_err(RootedScanError::ReadDirectory)?
        .next()
    {
        None => Ok(true),
        Some(Ok(_)) => Ok(false),
        Some(Err(error)) => Err(RootedScanError::ReadDirectory(error)),
    }
}

use crate::fs_util::directory_stream::DirectoryStream;

fn lstat_at(parent: RawFd, name: &OsStr, path: &Path) -> Result<libc::stat, RootedScanError> {
    let name = component_cstring(name)?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    let result = unsafe {
        // SAFETY: parent is live, name is one NUL-terminated component, and the
        // output buffer is valid for one stat structure.
        libc::fstatat(
            parent,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result < 0 {
        return Err(RootedScanError::Metadata {
            path: path.to_path_buf(),
            source: io::Error::last_os_error(),
        });
    }
    Ok(unsafe {
        // SAFETY: successful fstatat initialized the output buffer.
        stat.assume_init()
    })
}

pub(super) fn open_dir_at(
    parent: RawFd,
    name: &OsStr,
    path: &Path,
) -> Result<OwnedFd, RootedScanError> {
    let name = component_cstring(name)?;
    let fd = unsafe {
        // SAFETY: parent is live and name is one NUL-terminated component.
        libc::openat(
            parent,
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(RootedScanError::Metadata {
            path: path.to_path_buf(),
            source: io::Error::last_os_error(),
        });
    }
    Ok(unsafe {
        // SAFETY: successful openat returned a fresh owned descriptor.
        OwnedFd::from_raw_fd(fd)
    })
}

fn readlink_at(parent: RawFd, name: &OsStr, path: &Path) -> Result<PathBuf, RootedScanError> {
    let name = component_cstring(name)?;
    let mut capacity = 256_usize;
    loop {
        let mut buffer = vec![0_u8; capacity];
        let read = unsafe {
            // SAFETY: parent is live, name is one NUL-terminated component, and
            // buffer is writable for `capacity` bytes.
            libc::readlinkat(
                parent,
                name.as_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if read < 0 {
            return Err(RootedScanError::SymlinkTarget {
                path: path.to_path_buf(),
                source: io::Error::last_os_error(),
            });
        }
        let read = usize::try_from(read).map_err(|_| RootedScanError::SymlinkTarget {
            path: path.to_path_buf(),
            source: io::Error::other("negative readlink length"),
        })?;
        if read < buffer.len() {
            buffer.truncate(read);
            return Ok(PathBuf::from(OsString::from_vec(buffer)));
        }
        if capacity >= MAX_SYMLINK_TARGET_BYTES {
            return Err(RootedScanError::SymlinkTarget {
                path: path.to_path_buf(),
                source: io::Error::new(io::ErrorKind::InvalidData, "symlink target is too long"),
            });
        }
        capacity = capacity.saturating_mul(2).min(MAX_SYMLINK_TARGET_BYTES);
    }
}

fn component_cstring(name: &OsStr) -> Result<CString, RootedScanError> {
    CString::new(name.as_bytes()).map_err(|_| {
        RootedScanError::ReadDirectory(io::Error::new(
            io::ErrorKind::InvalidData,
            "directory entry contains NUL",
        ))
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use futures::StreamExt;

    #[test]
    fn parallel_preorder_matches_sequential_with_pruning_and_depth_limits() {
        let root = tempfile::tempdir().unwrap();
        crate::engine::scan_prefetch::tests::tree(root.path());
        let rooted = RootedFs::open_blocking(root.path().into()).unwrap();
        for include_git_dir in [false, true] {
            for max_depth in [None, Some(1), Some(2), Some(3)] {
                let request = ScanRequest {
                    include_git_dir,
                    max_depth,
                    ..Default::default()
                };
                let scan = |budget| {
                    let mut entries = Vec::new();
                    walk_tree_with(
                        &rooted,
                        request,
                        budget,
                        None,
                        None,
                        || false,
                        |entry| {
                            entries.push(entry.unwrap());
                            Ok(true)
                        },
                    )
                    .unwrap();
                    entries
                };
                assert_eq!(
                    scan(SortBudget::default()),
                    scan(SortBudget {
                        bytes: 90,
                        records: 3,
                        fan_in: 2
                    })
                );
            }
        }
    }

    #[tokio::test]
    async fn parallel_receiver_drop_drains_workers_and_releases_root() {
        let root = tempfile::tempdir().unwrap();
        crate::engine::scan_prefetch::tests::tree(root.path());
        let rooted = RootedFs::open_blocking(root.path().into()).unwrap();
        let weak = std::sync::Arc::downgrade(&rooted.root_fd);
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let worker = tokio::task::spawn_blocking(move || {
            destination_scan_worker(rooted, ScanRequest::default(), sender, None)
        });
        // Reach a child directory, where the pool has actually admitted work.
        for _ in 0..8 {
            assert!(receiver.recv().await.unwrap().is_ok());
        }
        drop(receiver);
        tokio::time::timeout(std::time::Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(weak.upgrade().is_none());
    }

    async fn collect(rooted: &RootedFs, request: ScanRequest) -> Vec<Entry> {
        rooted
            .entry_stream(request)
            .map(|entry| entry.unwrap())
            .collect::<Vec<_>>()
            .await
    }

    #[tokio::test]
    async fn mode000_tree_and_selected_scans_are_metadata_only() {
        use futures::TryStreamExt;
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses DAC; a green root run would not prove this regression.
        // SAFETY: geteuid has no pointer arguments or side effects.
        assert_ne!(
            unsafe { libc::geteuid() },
            0,
            "native mode000 proof requires an unprivileged UID"
        );
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        std::fs::write(&path, b"unreadable payload").unwrap();
        std::fs::hard_link(&path, root.path().join("alias")).unwrap();
        let held = File::open(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o0)).unwrap();
        assert_eq!(
            File::open(&path).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied,
            "fixture must deny a new payload open"
        );
        let rooted = RootedFs::open(root.path().into()).await.unwrap();
        let request = ScanRequest {
            metadata: crate::engine::scan::EntryMetadataRequest {
                unix_mode: true,
                hardlink_group: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let tree = collect(&rooted, request).await;
        let selected: Vec<Entry> = rooted
            .selected_entry_stream(RelativePath::new("file").unwrap(), request)
            .try_collect()
            .await
            .unwrap();
        assert_eq!(tree.len(), 2);
        assert_eq!(selected, [tree[1].clone()]);
        let metadata = held.metadata().unwrap();
        for entry in tree {
            assert_eq!(entry.size, metadata.len());
            assert_eq!(entry.unix_mode, Some(0));
            assert_eq!(
                entry.identity,
                metadata_identity(&metadata, EntryKind::File)
            );
            assert_eq!(
                entry.hardlink_group,
                Some(hardlink_group(metadata.dev(), metadata.ino()))
            );
        }
    }

    #[test]
    fn inspection_rejects_type_and_directory_replacement_between_observations() {
        let root = tempfile::tempdir().unwrap();
        let rooted = RootedFs::open_blocking(root.path().into()).unwrap();
        for directory in [false, true] {
            let path = root.path().join("entry");
            if directory {
                std::fs::create_dir(&path).unwrap();
            } else {
                std::fs::write(&path, b"original").unwrap();
            }
            let relative = RelativePath::new("entry").unwrap();
            let stat = lstat_at(
                rooted.root_fd.as_raw_fd(),
                OsStr::new("entry"),
                relative.as_path(),
            )
            .unwrap();
            std::fs::rename(&path, root.path().join("held")).unwrap();
            if directory {
                std::fs::create_dir(&path).unwrap();
            } else {
                std::os::unix::fs::symlink("held", &path).unwrap();
            }
            assert!(matches!(
                inspect_entry(
                    rooted.root_fd.as_raw_fd(),
                    OsStr::new("entry"),
                    &relative,
                    ScanRequest::default(),
                    stat
                ),
                Err(RootedScanError::EntryChanged(_))
            ));
            if directory {
                std::fs::remove_dir(&path).unwrap();
                std::fs::remove_dir(root.path().join("held")).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
                std::fs::remove_file(root.path().join("held")).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn closing_scan_releases_worker_root_and_discards_pending_entries() {
        let root = tempfile::TempDir::new().unwrap();
        for index in 0..1024 {
            std::fs::write(root.path().join(format!("n{index:04}")), b"leaf").unwrap();
        }
        for source in [false, true] {
            let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
            let held_root = std::sync::Arc::downgrade(&rooted.root_fd);
            let mut entries = if source {
                rooted.source_entry_stream(ScanRequest::default())
            } else {
                rooted.entry_stream(ScanRequest::default())
            };
            drop(rooted);
            // Stop with both queued groups and a partially consumed group.
            for _ in 0..8 {
                assert!(entries.next().await.unwrap().is_ok());
            }
            entries.close().await.unwrap();
            assert!(
                held_root.upgrade().is_none(),
                "scan worker still owns the root FD"
            );
            assert!(entries.next().await.is_none());
            entries.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn source_groups_preserve_rule_boundaries_order_and_short_tail() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["a", "b"] {
            let path = root.path().join(dir);
            std::fs::create_dir(&path).unwrap();
            for i in 0..70 {
                std::fs::write(path.join(format!("n{i:02}")), b"x").unwrap();
            }
        }
        std::fs::write(root.path().join("b/.ignore"), b"n*\n").unwrap();
        std::fs::write(root.path().join("n99"), b"tail").unwrap();
        let rooted = RootedFs::open(root.path().to_owned()).await.unwrap();
        let mut entries = rooted.source_entry_stream(Default::default());
        let mut paths = Vec::new();
        while let Some(entry) = entries.next().await {
            let entry = entry.unwrap();
            let path = entry.path.as_path();
            assert_eq!(
                entry.is_protected(),
                path.starts_with("b") && path.file_name().unwrap().as_bytes().starts_with(b"n")
            );
            paths.push(entry.path);
        }
        assert_eq!(paths.len(), 144);
        assert!(paths.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(paths.last().unwrap().as_path(), Path::new("n99"));
    }

    type TestScan = (
        tokio::sync::mpsc::Receiver<Result<Entry, BoxError>>,
        tokio::task::JoinHandle<Result<(), RootedScanError>>,
    );

    fn tiny_stream(rooted: RootedFs) -> TestScan {
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let worker = tokio::task::spawn_blocking(move || {
            walk_tree(
                &rooted,
                ScanRequest::default(),
                &sender,
                SortBudget {
                    bytes: 90,
                    records: 3,
                    fan_in: 2,
                },
                None,
                None,
            )
        });
        (receiver, worker)
    }

    #[tokio::test]
    async fn tiny_budget_wide_and_deep_scans_are_incremental_and_ordered() {
        if let Some(path) = std::env::var_os("SY_TEST_SCAN_FD_ROOT") {
            let rooted = RootedFs::open(PathBuf::from(path)).await.unwrap();
            let (mut receiver, worker) = tiny_stream(rooted);
            let mut count = 0;
            while let Some(entry) = receiver.recv().await {
                entry.unwrap();
                count += 1;
            }
            worker.await.unwrap().unwrap();
            assert_eq!(count, 180 * 2 + 511);
            return;
        }
        let root = tempfile::TempDir::new().unwrap();
        // A sibling at each level forces a closed parent run to be resumed.
        let mut path = root.path().to_path_buf();
        for _ in 0..180 {
            std::fs::create_dir(path.join("a")).unwrap();
            std::fs::write(path.join("z"), b"sibling").unwrap();
            path.push("a");
        }
        for index in (0..511).rev() {
            std::fs::write(path.join(format!("n{index:04}")), b"leaf").unwrap();
        }
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let (mut receiver, worker) = tiny_stream(rooted.clone());
        let mut previous = None;
        let mut count = 0;
        while let Some(entry) = receiver.recv().await {
            let entry = entry.unwrap();
            if let Some(previous) = &previous {
                assert!(previous < &entry.path)
            }
            previous = Some(entry.path);
            count += 1;
        }
        worker.await.unwrap().unwrap();
        assert_eq!(count, 180 * 2 + 511);

        let (mut receiver, worker) = tiny_stream(rooted);
        assert!(receiver.recv().await.unwrap().is_ok());
        drop(receiver);
        // Cancellation must end traversal even if it is currently building or
        // merging a run, not only when the output channel is full.
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
        match result {
            Ok(()) => {}
            Err(RootedScanError::Scratch(error)) if error.kind() == io::ErrorKind::Interrupted => {}
            other => panic!("unexpected cancellation result: {other:?}"),
        }

        // Enforce a real descriptor ceiling in an isolated process; changing
        // this test process's limit would race unrelated parallel tests. Depth
        // exceeds the ceiling, so retaining even one FD per ancestor fails.
        use std::os::unix::process::CommandExt;
        let scratch = tempfile::TempDir::new().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "rooted_fs::scan::tests::tiny_budget_wide_and_deep_scans_are_incremental_and_ordered"])
            .env("SY_TEST_SCAN_FD_ROOT", root.path())
            .env("TMPDIR", scratch.path());
        unsafe {
            // SAFETY: the pre-exec hook only invokes async-signal-safe resource
            // limit syscalls, with valid local buffers; no locks/allocations.
            child.pre_exec(|| {
                let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
                if libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) != 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut limit = limit.assume_init();
                limit.rlim_cur = limit.rlim_cur.min(32);
                if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = child.output().unwrap();
        assert!(
            output.status.success(),
            "descriptor-limited scan failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn resumed_directory_checks_every_ancestor_and_never_follows_links() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(root.path().join("parent/child")).unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let mut spool = NameSpool::new(SortBudget::default()).unwrap();
        let run = spool.sort(std::iter::empty(), || false).unwrap();
        let mut stack = Continuations::new(spool.health()).unwrap();
        let mut directory = rooted.root_fd.try_clone().unwrap();
        for (depth, name) in [None, Some("parent"), Some("child")]
            .into_iter()
            .enumerate()
        {
            if let Some(name) = name {
                directory =
                    open_dir_at(directory.as_raw_fd(), OsStr::new(name), Path::new(name)).unwrap();
            }
            let (device, inode) = directory_identity(&directory, Path::new("")).unwrap();
            stack
                .write(depth, Continuation { run, device, inode })
                .unwrap();
        }
        drop(directory);
        // Keep the leaf inode unchanged, but substitute its ancestor.
        std::fs::rename(root.path().join("parent"), root.path().join("old")).unwrap();
        std::fs::create_dir(root.path().join("parent")).unwrap();
        std::fs::rename(
            root.path().join("old/child"),
            root.path().join("parent/child"),
        )
        .unwrap();
        assert!(matches!(
            reopen_directory(&rooted, Path::new("parent/child"), &mut stack),
            Err(RootedScanError::DirectoryChanged(_))
        ));
        std::fs::remove_dir_all(root.path().join("parent")).unwrap();
        std::os::unix::fs::symlink(root.path().join("old"), root.path().join("parent")).unwrap();
        assert!(reopen_directory(&rooted, Path::new("parent/child"), &mut stack).is_err());
    }

    #[test]
    fn truncated_sorted_source_run_never_completes_or_emits_entries() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("original"), b"source").unwrap();
        let rooted = RootedFs::open_blocking(root.path().into()).unwrap();
        let mut scope = crate::engine::ignore_scope::SourceIgnoreScope::new(root.path(), false);
        scope.prepare_source().unwrap();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        crate::engine::scan_sort::truncate_next_sorted_run();
        let error = walk_tree(
            &rooted,
            ScanRequest::default(),
            &sender,
            SortBudget::default(),
            Some(&mut scope),
            None,
        )
        .unwrap_err();
        assert!(matches!(error, RootedScanError::Scratch(_)));
        assert!(receiver.try_recv().is_err());
        assert_eq!(
            std::fs::read(root.path().join("original")).unwrap(),
            b"source"
        );
    }

    #[tokio::test]
    async fn scan_is_ordered_and_identity_safe() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("b")).unwrap();
        std::fs::create_dir(root.path().join("a")).unwrap();
        std::fs::write(root.path().join("z"), b"z").unwrap();
        std::fs::write(root.path().join("a/file"), b"a").unwrap();
        std::fs::write(root.path().join("a.ext"), b"prefix sibling").unwrap();
        // APFS rejects non-UTF-8 filesystem names; the spool round-trip test
        // exercises native bytes on all Unix hosts without that limitation.
        #[cfg(target_os = "linux")]
        std::fs::write(root.path().join(OsString::from_vec(vec![0xff])), b"native").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        let entries = collect(&rooted, ScanRequest::default()).await;
        assert!(entries.windows(2).all(|pair| pair[0].path < pair[1].path));
        assert!(entries.iter().all(|entry| entry.identity.is_some()));
    }

    #[tokio::test]
    async fn concurrent_scans_have_independent_directory_cursors() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(root.path().join("dir")).unwrap();
        std::fs::write(root.path().join("a"), b"a").unwrap();
        std::fs::write(root.path().join("dir/b"), b"b").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();

        let (left, right) = tokio::join!(
            collect(&rooted, ScanRequest::default()),
            collect(&rooted, ScanRequest::default()),
        );
        let expected = [Path::new("a"), Path::new("dir"), Path::new("dir/b")];
        for entries in [&left, &right] {
            assert_eq!(entries.len(), expected.len());
            assert!(entries
                .iter()
                .zip(expected)
                .all(|(entry, path)| entry.path.as_path() == path));
        }
    }

    #[tokio::test]
    async fn zero_depth_scan_emits_no_entries() {
        let root = tempfile::TempDir::new().unwrap();
        std::fs::write(root.path().join("file"), b"data").unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let request = ScanRequest {
            max_depth: Some(0),
            ..ScanRequest::default()
        };

        assert!(collect(&rooted, request).await.is_empty());
    }

    #[tokio::test]
    async fn scan_remains_on_pinned_root_after_path_swap() {
        let parent = tempfile::TempDir::new().unwrap();
        let outside = tempfile::TempDir::new().unwrap();
        let root_path = parent.path().join("root");
        let moved_path = parent.path().join("moved");
        std::fs::create_dir(&root_path).unwrap();
        std::fs::write(root_path.join("inside"), b"inside").unwrap();
        std::fs::write(outside.path().join("outside"), b"outside").unwrap();
        let rooted = RootedFs::open(root_path.clone()).await.unwrap();

        std::fs::rename(&root_path, &moved_path).unwrap();
        std::os::unix::fs::symlink(outside.path(), &root_path).unwrap();

        let entries = collect(&rooted, ScanRequest::default()).await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path.as_path(), Path::new("inside"));
    }

    #[tokio::test]
    async fn selected_scan_uses_held_root_and_only_the_physical_name() {
        use futures::TryStreamExt;
        let parent = tempfile::tempdir().unwrap();
        let original = parent.path().join("root");
        let retained = parent.path().join("retained");
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("selected"), b"original").unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(original.join("sibling")).unwrap();
        let rooted = RootedFs::open(original.clone()).await.unwrap();
        std::fs::rename(&original, &retained).unwrap();
        std::fs::create_dir(&original).unwrap();
        std::fs::write(original.join("selected"), b"foreign bytes").unwrap();
        let request = ScanRequest::default();
        let selected = RelativePath::new("selected").unwrap();
        let entries = rooted
            .selected_entry_stream(selected.clone(), request)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, selected);
        assert_eq!(entries[0].size, b"original".len() as u64);
        assert!(rooted
            .selected_entry_stream(RelativePath::new("missing").unwrap(), request)
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .is_empty());
        // Actual lookup/type failures must not become an absent observation;
        // multi-component requests must never inspect a parent subtree.
        for path in [
            "sibling".to_string(),
            "x".repeat(1024),
            "parent/selected".into(),
        ] {
            let mut stream =
                rooted.selected_entry_stream(RelativePath::new(path).unwrap(), request);
            assert!(stream.next().await.unwrap().is_err());
            stream.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn scan_refuses_gitignore_mode_until_it_is_descriptor_safe() {
        let root = tempfile::TempDir::new().unwrap();
        let rooted = RootedFs::open(root.path().to_path_buf()).await.unwrap();
        let request = ScanRequest {
            respect_gitignore: true,
            ..ScanRequest::default()
        };
        let mut entries = rooted.entry_stream(request);
        assert!(entries.next().await.unwrap().is_err());
    }
}
