//! Destination-driven vertical slice for ordinary local trees.
//!
//! This is deliberately not the existing whole-tree controller: each source
//! and destination directory is listed, merged and acted on before later
//! siblings are discovered. It supports regular files and directories only;
//! unsupported entries stop admission after any already-published independent
//! work, matching the replacement contract in `docs/architecture.md`.

use super::sys::{
    apply_fd_metadata, component_cstring, open_dir_at, open_file_at, stat_at_no_follow, stat_fd,
};
use super::{RootedFs, RootedFsError};
use crate::endpoint::publication::PublicationAdmission;
use crate::endpoint::ExpectedDestination;
use crate::engine::domain::{EntryIdentity, EntryKind, RelativePath, Timestamp};
use crate::engine::scan_sort::{NameReader, NameSpool, RunCursor, SortBudget};
use crate::fs_util::directory_stream::DirectoryStream;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(crate) struct DestinationDrivenOptions {
    pub dry_run: bool,
    pub preserve_times: bool,
    pub preserve_permissions: bool,
    pub ignore_times: bool,
    pub size_only: bool,
    pub modify_window: u64,
    pub ignore_existing: bool,
    pub existing_only: bool,
    pub update_only: bool,
    pub cancelled: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DestinationDrivenStats {
    pub files_scanned: u64,
    pub files_created: u64,
    pub files_updated: u64,
    pub files_skipped: usize,
    pub dirs_created: u64,
    pub bytes_transferred: u64,
    pub bytes_would_add: u64,
    pub bytes_would_change: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DestinationDrivenError {
    pub path: PathBuf,
    pub message: String,
}

#[derive(Debug, Clone)]
pub(crate) struct DestinationDrivenOutcome {
    pub stats: DestinationDrivenStats,
    pub error: Option<DestinationDrivenError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SliceKind {
    File,
    Directory,
    Symlink,
    Special,
}

#[derive(Clone)]
struct Observed {
    name: OsString,
    kind: SliceKind,
    size: u64,
    modified: Timestamp,
    mode: u32,
    identity: Option<EntryIdentity>,
    stat: libc::stat,
}

pub(crate) fn run_local(
    source: &RootedFs,
    destination: &RootedFs,
    options: DestinationDrivenOptions,
) -> DestinationDrivenOutcome {
    let mut outcome = DestinationDrivenOutcome {
        stats: DestinationDrivenStats::default(),
        error: None,
    };
    let source_root_stat = match stat_fd(source.root_fd.as_raw_fd()) {
        Ok(stat) => stat,
        Err(error) => {
            outcome.error = Some(DestinationDrivenError {
                path: PathBuf::new(),
                message: format!("cannot inspect source root: {error}"),
            });
            return outcome;
        }
    };
    if source_root_stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        outcome.error = Some(DestinationDrivenError {
            path: PathBuf::new(),
            message: "destination-driven slice requires a source directory".into(),
        });
        return outcome;
    }
    let destination_root_stat = match stat_fd(destination.root_fd.as_raw_fd()) {
        Ok(stat) => stat,
        Err(error) => {
            outcome.error = Some(DestinationDrivenError {
                path: PathBuf::new(),
                message: format!("cannot inspect destination root: {error}"),
            });
            return outcome;
        }
    };
    if destination_root_stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        outcome.error = Some(DestinationDrivenError {
            path: PathBuf::new(),
            message: "destination-driven slice requires a destination directory".into(),
        });
        return outcome;
    }
    let (source_fd, destination_fd) =
        match (source.root_fd.try_clone(), destination.root_fd.try_clone()) {
            (Ok(source_fd), Ok(destination_fd)) => (source_fd, destination_fd),
            (Err(error), _) | (_, Err(error)) => {
                outcome.error = Some(DestinationDrivenError {
                    path: PathBuf::new(),
                    message: format!("cannot clone root directory: {error}"),
                });
                return outcome;
            }
        };
    let spool = match NameSpool::new_in(SortBudget::default(), &std::env::temp_dir()) {
        Ok(mut spool) => {
            spool.keep_small_runs_resident();
            spool
        }
        Err(error) => {
            outcome.error = Some(DestinationDrivenError {
                path: PathBuf::new(),
                message: format!("cannot create name spool: {error}"),
            });
            return outcome;
        }
    };
    let mut engine = Engine {
        destination,
        options,
        spool,
        stats: DestinationDrivenStats::default(),
        error: None,
    };
    engine.process_directory(
        &source_fd,
        Some(&destination_fd),
        Path::new(""),
        None,
        None,
        false,
    );
    outcome.stats = engine.stats.clone();
    outcome.error = engine.error.clone();
    if outcome.error.is_none() && engine.options.cancelled.load(Ordering::Acquire) {
        outcome.error = Some(DestinationDrivenError {
            path: PathBuf::new(),
            message: "cancelled".into(),
        });
    }
    let _ = engine.spool.close();
    outcome
}

struct Engine<'a> {
    destination: &'a RootedFs,
    options: DestinationDrivenOptions,
    spool: NameSpool,
    stats: DestinationDrivenStats,
    error: Option<DestinationDrivenError>,
}

impl<'a> Engine<'a> {
    fn fail(&mut self, path: &Path, message: impl Into<String>) -> bool {
        if self.error.is_none() {
            self.error = Some(DestinationDrivenError {
                path: path.to_path_buf(),
                message: message.into(),
            });
        }
        false
    }

    fn fail_rooted(&mut self, path: &Path, error: RootedFsError) -> bool {
        self.fail(path, error.to_string())
    }

    fn cancelled(&self) -> bool {
        self.options.cancelled.load(Ordering::Acquire)
    }

    fn check_cancelled(&mut self, path: &Path) -> bool {
        if self.cancelled() {
            return self.fail(path, "cancelled");
        }
        true
    }

    fn sorted_run(
        &mut self,
        directory: &OwnedFd,
        rel: &Path,
    ) -> Result<RunCursor, DestinationDrivenError> {
        let stream = DirectoryStream::open(directory.as_raw_fd()).map_err(|error| {
            DestinationDrivenError {
                path: rel.to_path_buf(),
                message: format!("cannot list directory: {error}"),
            }
        })?;
        let cancelled = self.options.cancelled.clone();
        self.spool
            .sort(stream, || cancelled.load(Ordering::Acquire))
            .map_err(|error| DestinationDrivenError {
                path: rel.to_path_buf(),
                message: format!("cannot sort directory listing: {error}"),
            })
    }

    fn next_name(
        reader: &mut NameReader,
        rel: &Path,
    ) -> Result<Option<OsString>, DestinationDrivenError> {
        reader.next().map_err(|error| DestinationDrivenError {
            path: rel.to_path_buf(),
            message: format!("cannot read directory listing: {error}"),
        })
    }

    fn observe(
        parent: &OwnedFd,
        name: &OsString,
        rel: &Path,
        is_source: bool,
    ) -> Result<Observed, DestinationDrivenError> {
        validate_relative_bounds(rel).map_err(|message| DestinationDrivenError {
            path: rel.to_path_buf(),
            message,
        })?;
        let stat = stat_at_no_follow(parent.as_raw_fd(), name).map_err(|error| {
            DestinationDrivenError {
                path: rel.to_path_buf(),
                message: format!("cannot inspect entry: {error}"),
            }
        })?;
        let kind = match stat.st_mode & libc::S_IFMT {
            libc::S_IFDIR => SliceKind::Directory,
            libc::S_IFREG => SliceKind::File,
            libc::S_IFLNK => SliceKind::Symlink,
            _ => SliceKind::Special,
        };
        let identity = match kind {
            SliceKind::File => {
                if is_source {
                    crate::endpoint::source_identity::stat_identity(&stat, EntryKind::File)
                } else {
                    crate::endpoint::local_identity::stat_identity(&stat, EntryKind::File)
                }
            }
            SliceKind::Directory => {
                if is_source {
                    crate::endpoint::source_identity::stat_identity(&stat, EntryKind::Directory)
                } else {
                    crate::endpoint::local_identity::stat_identity(&stat, EntryKind::Directory)
                }
            }
            SliceKind::Symlink => {
                if is_source {
                    crate::endpoint::source_identity::stat_identity(&stat, EntryKind::Symlink)
                } else {
                    crate::endpoint::local_identity::stat_identity(&stat, EntryKind::Symlink)
                }
            }
            SliceKind::Special => None,
        };
        let modified = Timestamp::new(
            stat.st_mtime as i64,
            u32::try_from(stat.st_mtime_nsec).map_err(|_| DestinationDrivenError {
                path: rel.to_path_buf(),
                message: "timestamp nanoseconds out of range".into(),
            })?,
        )
        .map_err(|_| DestinationDrivenError {
            path: rel.to_path_buf(),
            message: "timestamp out of range".into(),
        })?;
        let size = u64::try_from(stat.st_size).map_err(|_| DestinationDrivenError {
            path: rel.to_path_buf(),
            message: "negative entry size".into(),
        })?;
        #[allow(clippy::unnecessary_cast)]
        let mode = (stat.st_mode & 0o7777) as u32;
        Ok(Observed {
            name: name.clone(),
            kind,
            size,
            modified,
            mode,
            identity,
            stat,
        })
    }
}

impl<'a> Engine<'a> {
    fn process_directory(
        &mut self,
        source_fd: &OwnedFd,
        destination_fd: Option<&OwnedFd>,
        rel: &Path,
        source_obs: Option<&Observed>,
        destination_obs: Option<&Observed>,
        destination_created: bool,
    ) -> bool {
        if !self.check_cancelled(rel) {
            return false;
        }
        let source_run = match self.sorted_run(source_fd, rel) {
            Ok(run) => run,
            Err(error) => {
                self.error = Some(error);
                return false;
            }
        };
        let destination_run = match destination_fd {
            Some(fd) => match self.sorted_run(fd, rel) {
                Ok(run) => Some(run),
                Err(error) => {
                    self.error = Some(error);
                    let _ = self.spool.remove(source_run);
                    return false;
                }
            },
            None => None,
        };
        let mut source_reader = match self.spool.open(source_run) {
            Ok(reader) => reader,
            Err(error) => {
                let _ = destination_run.map(|run| self.spool.remove(run));
                return self.fail(rel, format!("cannot open source listing: {error}"));
            }
        };
        let mut destination_reader = match destination_run {
            Some(run) => match self.spool.open(run) {
                Ok(reader) => Some(reader),
                Err(error) => {
                    drop(source_reader);
                    let _ = self.spool.remove(source_run);
                    return self.fail(rel, format!("cannot open destination listing: {error}"));
                }
            },
            None => None,
        };
        let mut source_head = match Self::next_name(&mut source_reader, rel) {
            Ok(head) => head,
            Err(error) => {
                self.error = Some(error);
                drop(destination_reader);
                drop(source_reader);
                let _ = self.spool.remove(source_run);
                if let Some(run) = destination_run {
                    let _ = self.spool.remove(run);
                }
                return false;
            }
        };
        let mut destination_head = match &mut destination_reader {
            Some(reader) => match Self::next_name(reader, rel) {
                Ok(head) => head,
                Err(error) => {
                    self.error = Some(error);
                    drop(destination_reader);
                    drop(source_reader);
                    let _ = self.spool.remove(source_run);
                    if let Some(run) = destination_run {
                        let _ = self.spool.remove(run);
                    }
                    return false;
                }
            },
            None => None,
        };
        while source_head.is_some() || destination_head.is_some() {
            if self.error.is_some() || !self.check_cancelled(rel) {
                break;
            }
            let take_source = match (&source_head, &destination_head) {
                (Some(source), Some(destination)) => {
                    source.as_os_str().as_bytes() <= destination.as_os_str().as_bytes()
                }
                (Some(_), None) => true,
                _ => false,
            };
            let take_destination = match (&source_head, &destination_head) {
                (Some(source), Some(destination)) => {
                    destination.as_os_str().as_bytes() <= source.as_os_str().as_bytes()
                }
                (None, Some(_)) => true,
                _ => false,
            };
            let source_name = if take_source {
                source_head.take()
            } else {
                None
            };
            let destination_name = if take_destination {
                destination_head.take()
            } else {
                None
            };
            if source_name.is_some() {
                match Self::next_name(&mut source_reader, rel) {
                    Ok(head) => source_head = head,
                    Err(error) => {
                        self.error = Some(error);
                        break;
                    }
                }
            }
            if destination_name.is_some() {
                if let Some(reader) = &mut destination_reader {
                    match Self::next_name(reader, rel) {
                        Ok(head) => destination_head = head,
                        Err(error) => {
                            self.error = Some(error);
                            break;
                        }
                    }
                }
            }
            let name_for_rel = source_name
                .as_ref()
                .or(destination_name.as_ref())
                .expect("merge produced a name");
            let child_rel = if rel.as_os_str().is_empty() {
                PathBuf::from(name_for_rel.as_os_str())
            } else {
                rel.join(name_for_rel.as_os_str())
            };
            let source_observed = match &source_name {
                Some(name) => match Self::observe(source_fd, name, &child_rel, true) {
                    Ok(observed) => Some(observed),
                    Err(error) => {
                        self.error = Some(error);
                        break;
                    }
                },
                None => None,
            };
            let destination_observed = match (&destination_name, destination_fd) {
                (Some(name), Some(fd)) => match Self::observe(fd, name, &child_rel, false) {
                    Ok(observed) => Some(observed),
                    Err(error) => {
                        self.error = Some(error);
                        break;
                    }
                },
                _ => None,
            };
            if !self.handle_entry(
                source_fd,
                destination_fd,
                &child_rel,
                source_observed,
                destination_observed,
            ) {
                break;
            }
        }
        drop(destination_reader);
        drop(source_reader);
        let _ = self.spool.remove(source_run);
        if let Some(run) = destination_run {
            let _ = self.spool.remove(run);
        }
        if self.error.is_some() {
            return false;
        }
        self.finalize_directory(
            source_fd,
            destination_fd,
            rel,
            source_obs,
            destination_obs,
            destination_created,
        )
    }
}

impl<'a> Engine<'a> {
    fn handle_entry(
        &mut self,
        source_fd: &OwnedFd,
        destination_fd: Option<&OwnedFd>,
        rel: &Path,
        source: Option<Observed>,
        destination: Option<Observed>,
    ) -> bool {
        let Some(source) = source else {
            return true;
        };
        match source.kind {
            SliceKind::Directory => {
                if let Some(destination_observed) = &destination {
                    if destination_observed.kind != SliceKind::Directory {
                        return self.fail(
                            rel,
                            "source directory would replace a non-directory destination entry",
                        );
                    }
                }
                let child_source_fd = match open_dir_at(source_fd.as_raw_fd(), &source.name) {
                    Ok(fd) => fd,
                    Err(error) => {
                        return self.fail(rel, format!("cannot open source directory: {error}"))
                    }
                };
                if !self.verify_same_inode(&child_source_fd, &source.stat, rel) {
                    return false;
                }
                match destination_fd {
                    None => {
                        self.stats.dirs_created = self.stats.dirs_created.saturating_add(1);
                        self.process_directory(
                            &child_source_fd,
                            None,
                            rel,
                            Some(&source),
                            None,
                            false,
                        )
                    }
                    Some(parent_destination_fd) => {
                        if let Some(destination_observed) = &destination {
                            let child_destination_fd = match open_dir_at(
                                parent_destination_fd.as_raw_fd(),
                                &source.name,
                            ) {
                                Ok(fd) => fd,
                                Err(error) => {
                                    return self.fail(
                                        rel,
                                        format!("cannot open destination directory: {error}"),
                                    )
                                }
                            };
                            if !self.verify_same_inode(
                                &child_destination_fd,
                                &destination_observed.stat,
                                rel,
                            ) {
                                return false;
                            }
                            self.process_directory(
                                &child_source_fd,
                                Some(&child_destination_fd),
                                rel,
                                Some(&source),
                                Some(destination_observed),
                                false,
                            )
                        } else {
                            self.stats.dirs_created = self.stats.dirs_created.saturating_add(1);
                            if self.options.dry_run {
                                return self.process_directory(
                                    &child_source_fd,
                                    None,
                                    rel,
                                    Some(&source),
                                    None,
                                    false,
                                );
                            }
                            let child_destination_fd = match self.create_directory(
                                parent_destination_fd,
                                &source.name,
                                rel,
                            ) {
                                Ok(fd) => fd,
                                Err(error) => {
                                    self.error = Some(error);
                                    return false;
                                }
                            };
                            self.process_directory(
                                &child_source_fd,
                                Some(&child_destination_fd),
                                rel,
                                Some(&source),
                                None,
                                true,
                            )
                        }
                    }
                }
            }
            SliceKind::File => {
                self.stats.files_scanned = self.stats.files_scanned.saturating_add(1);
                if let Some(destination_observed) = &destination {
                    if destination_observed.kind != SliceKind::File {
                        return self.fail(
                            rel,
                            "source file would replace a non-regular-file destination entry",
                        );
                    }
                }
                if self.options.existing_only && destination.is_none() {
                    self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
                    return true;
                }
                if self.options.ignore_existing && destination.is_some() {
                    self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
                    return true;
                }
                if self.options.update_only {
                    if let Some(destination_observed) = &destination {
                        if destination_observed.modified > source.modified {
                            self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
                            return true;
                        }
                    }
                }
                let mode_differs = self.options.preserve_permissions
                    && destination
                        .as_ref()
                        .is_some_and(|observed| observed.mode != source.mode);
                if !mode_differs && self.quick_equal(&source, destination.as_ref()) {
                    self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
                    return true;
                }
                if self.options.dry_run {
                    if destination.is_none() {
                        self.stats.files_created = self.stats.files_created.saturating_add(1);
                        self.stats.bytes_would_add =
                            self.stats.bytes_would_add.saturating_add(source.size);
                    } else {
                        self.stats.files_updated = self.stats.files_updated.saturating_add(1);
                        self.stats.bytes_would_change =
                            self.stats.bytes_would_change.saturating_add(source.size);
                    }
                    return true;
                }
                let Some(parent_destination_fd) = destination_fd else {
                    return self.fail(rel, "destination parent is missing during publication");
                };
                self.copy_file(
                    source_fd,
                    &source,
                    parent_destination_fd,
                    destination.as_ref(),
                    rel,
                )
            }
            SliceKind::Symlink => self.fail(
                rel,
                "symlinks are not supported by the destination-driven slice",
            ),
            SliceKind::Special => self.fail(
                rel,
                "special files are not supported by the destination-driven slice",
            ),
        }
    }

    fn quick_equal(&self, source: &Observed, destination: Option<&Observed>) -> bool {
        let Some(destination) = destination else {
            return false;
        };
        if source.size != destination.size {
            return false;
        }
        if self.options.size_only || self.options.ignore_times {
            return true;
        }
        timestamp_differs_within(
            source.modified,
            destination.modified,
            self.options.modify_window,
        )
    }
}

impl<'a> Engine<'a> {
    fn verify_same_inode(&mut self, fd: &OwnedFd, expected: &libc::stat, rel: &Path) -> bool {
        match stat_fd(fd.as_raw_fd()) {
            Ok(current)
                if same_inode(&current, expected)
                    && current.st_mode & libc::S_IFMT == libc::S_IFDIR =>
            {
                true
            }
            Ok(_) => self.fail(rel, "directory identity changed during traversal"),
            Err(error) => self.fail(rel, format!("cannot verify directory identity: {error}")),
        }
    }

    fn create_directory(
        &mut self,
        parent: &OwnedFd,
        name: &OsStr,
        rel: &Path,
    ) -> Result<OwnedFd, DestinationDrivenError> {
        let make_error = |message: String| DestinationDrivenError {
            path: rel.to_path_buf(),
            message,
        };
        let component = component_cstring(name)
            .map_err(|error| make_error(format!("invalid directory name: {error}")))?;
        let result = unsafe {
            // SAFETY: parent is held and component is a live NUL-terminated name.
            libc::mkdirat(parent.as_raw_fd(), component.as_ptr(), 0o777)
        };
        if result != 0 {
            return Err(make_error(format!(
                "cannot create destination directory: {}",
                io::Error::last_os_error()
            )));
        }
        let fd = open_dir_at(parent.as_raw_fd(), name)
            .map_err(|error| make_error(format!("cannot open created directory: {error}")))?;
        let stat = stat_fd(fd.as_raw_fd())
            .map_err(|error| make_error(format!("cannot inspect created directory: {error}")))?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(make_error(
                "created destination entry is not a directory".into(),
            ));
        }
        Ok(fd)
    }

    fn finalize_directory(
        &mut self,
        source_fd: &OwnedFd,
        destination_fd: Option<&OwnedFd>,
        rel: &Path,
        source_obs: Option<&Observed>,
        destination_obs: Option<&Observed>,
        destination_created: bool,
    ) -> bool {
        if rel.as_os_str().is_empty() {
            return true;
        }
        let Some(destination_fd) = destination_fd else {
            return true;
        };
        if let Some(source_obs) = source_obs {
            if !self.verify_same_inode(source_fd, &source_obs.stat, rel) {
                return false;
            }
        }
        if let Some(destination_obs) = destination_obs {
            if !self.verify_same_inode(destination_fd, &destination_obs.stat, rel) {
                return false;
            }
        }
        if self.options.dry_run {
            return true;
        }
        let mode = if destination_created && self.options.preserve_permissions {
            source_obs.map(|observed| observed.mode)
        } else {
            None
        };
        let modified = if self.options.preserve_times {
            source_obs.map(|observed| observed.modified)
        } else {
            None
        };
        if mode.is_none() && modified.is_none() {
            return true;
        }
        match apply_fd_metadata(destination_fd.as_raw_fd(), mode, modified, false) {
            Ok(()) => true,
            Err(error) => self.fail_rooted(rel, error),
        }
    }
}

impl<'a> Engine<'a> {
    fn copy_file(
        &mut self,
        source_parent: &OwnedFd,
        source: &Observed,
        _destination_parent: &OwnedFd,
        destination: Option<&Observed>,
        rel: &Path,
    ) -> bool {
        let relative = match RelativePath::new(rel.to_path_buf()) {
            Ok(relative) => relative,
            Err(error) => return self.fail(rel, format!("invalid destination path: {error}")),
        };
        let expected = match destination {
            None => ExpectedDestination::Absent,
            Some(observed) => match observed.identity {
                Some(identity) => ExpectedDestination::Unchanged(identity),
                None => {
                    return self.fail(
                        rel,
                        "destination file has no identity for staged replacement",
                    )
                }
            },
        };
        let mut staged = match self
            .destination
            .begin_staged_file_with_expectation_blocking(&relative, expected)
        {
            Ok(staged) => staged,
            Err(error) => return self.fail_rooted(rel, error),
        };
        let copied = self.copy_into_stage(&mut staged, source_parent, source, rel);
        match copied {
            Ok(bytes) => {
                if self.cancelled() {
                    let _ = staged.abort();
                    return self.fail(rel, "cancelled");
                }
                match staged.commit_finalized_blocking(&PublicationAdmission::default()) {
                    Ok(_) => {
                        if destination.is_none() {
                            self.stats.files_created = self.stats.files_created.saturating_add(1);
                        } else {
                            self.stats.files_updated = self.stats.files_updated.saturating_add(1);
                        }
                        self.stats.bytes_transferred =
                            self.stats.bytes_transferred.saturating_add(bytes);
                        true
                    }
                    Err(error) => self.fail_rooted(rel, error),
                }
            }
            Err(error) => {
                let abort_error = staged.abort().err().map(|error| error.to_string());
                match abort_error {
                    Some(abort_error) => {
                        self.fail(rel, format!("{error}; abort failed: {abort_error}"))
                    }
                    None => self.fail_rooted(rel, error),
                }
            }
        }
    }

    fn copy_into_stage(
        &self,
        staged: &mut crate::rooted_fs::RootedStagedFile,
        source_parent: &OwnedFd,
        source: &Observed,
        rel: &Path,
    ) -> Result<u64, RootedFsError> {
        let mut input: File = open_file_at(source_parent.as_raw_fd(), &source.name)?;
        let opened = stat_fd(input.as_raw_fd())?;
        if opened.st_mode & libc::S_IFMT != libc::S_IFREG
            || !same_file_version(&opened, &source.stat)
        {
            return Err(RootedFsError::SourceBindingChanged(rel.to_path_buf()));
        }
        let expected_identity =
            crate::endpoint::source_identity::stat_identity(&opened, EntryKind::File);
        if source.identity.is_some() && expected_identity != source.identity {
            return Err(RootedFsError::SourceBindingChanged(rel.to_path_buf()));
        }
        let mut hasher = blake3::Hasher::new();
        let mut buffer = vec![0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            if self.cancelled() {
                return Err(RootedFsError::Io(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "cancelled",
                )));
            }
            let read = input.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            let chunk = &buffer[..read];
            hasher.update(chunk);
            staged.file_mut().write_all(chunk)?;
            total = total
                .checked_add(read as u64)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "file size overflow"))?;
        }
        let finished = stat_fd(input.as_raw_fd())?;
        if !same_file_version(&finished, &source.stat) || total != source.size {
            return Err(RootedFsError::SourceBindingChanged(rel.to_path_buf()));
        }
        let finished_identity =
            crate::endpoint::source_identity::stat_identity(&finished, EntryKind::File);
        if source.identity.is_some() && finished_identity != source.identity {
            return Err(RootedFsError::SourceBindingChanged(rel.to_path_buf()));
        }
        drop(input);
        let modified = if self.options.preserve_times {
            Some(source.modified)
        } else {
            None
        };
        staged.apply_metadata_blocking(Some(source.mode), modified)?;
        let staged_hash = staged.staged_hash_blocking()?;
        if staged_hash != *hasher.finalize().as_bytes() {
            return Err(RootedFsError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "staged file digest mismatch",
            )));
        }
        Ok(total)
    }
}

fn validate_relative_bounds(rel: &Path) -> Result<(), String> {
    let mut bytes = 2usize;
    let mut count = 0usize;
    for component in rel.components() {
        bytes += 2 + component.as_os_str().as_bytes().len();
        count += 1;
        if bytes > crate::protocol::MAX_WIRE_PATH_BYTES
            || count > crate::protocol::MAX_WIRE_COMPONENTS
        {
            return Err("path exceeds destination-driven slice bounds".into());
        }
    }
    Ok(())
}

fn same_inode(left: &libc::stat, right: &libc::stat) -> bool {
    left.st_dev == right.st_dev && left.st_ino == right.st_ino
}

fn same_file_version(left: &libc::stat, right: &libc::stat) -> bool {
    same_inode(left, right)
        && left.st_mode == right.st_mode
        && left.st_nlink == right.st_nlink
        && left.st_size == right.st_size
        && left.st_mtime == right.st_mtime
        && left.st_mtime_nsec == right.st_mtime_nsec
        && left.st_ctime == right.st_ctime
        && left.st_ctime_nsec == right.st_ctime_nsec
}

fn timestamp_ns(value: Timestamp) -> i128 {
    i128::from(value.seconds()) * 1_000_000_000 + i128::from(value.nanoseconds())
}

fn timestamp_differs_within(left: Timestamp, right: Timestamp, window_seconds: u64) -> bool {
    let difference = (timestamp_ns(left) - timestamp_ns(right)).abs();
    difference <= i128::from(window_seconds) * 1_000_000_000
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    fn options(dry_run: bool) -> DestinationDrivenOptions {
        DestinationDrivenOptions {
            dry_run,
            preserve_times: true,
            preserve_permissions: false,
            ignore_times: false,
            size_only: false,
            modify_window: 0,
            ignore_existing: false,
            existing_only: false,
            update_only: false,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    fn set_mtime(path: &Path, seconds: i64) {
        filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(seconds, 0)).unwrap();
    }

    #[tokio::test]
    async fn creates_updates_skips_and_preserves_directory_times() {
        let source_dir = tempfile::tempdir().unwrap();
        let destination_dir = tempfile::tempdir().unwrap();
        let source = source_dir.path();
        let destination = destination_dir.path();
        std::fs::create_dir_all(source.join("a/b")).unwrap();
        std::fs::create_dir_all(destination.join("a/b")).unwrap();
        std::fs::write(source.join("a/b/changed.txt"), b"new-content").unwrap();
        std::fs::write(destination.join("a/b/changed.txt"), b"old-content").unwrap();
        std::fs::write(source.join("a/b/fresh.txt"), b"fresh").unwrap();
        std::fs::write(source.join("same.txt"), b"same").unwrap();
        std::fs::write(destination.join("same.txt"), b"same").unwrap();
        set_mtime(&source.join("same.txt"), 111);
        set_mtime(&destination.join("same.txt"), 111);
        set_mtime(&source.join("a/b"), 222);
        set_mtime(&source.join("a"), 333);
        let source_root = RootedFs::open_local_source_blocking(source.to_path_buf()).unwrap();
        let destination_root = RootedFs::open(destination.to_path_buf()).await.unwrap();
        let outcome = run_local(&source_root, &destination_root, options(false));
        assert_eq!(outcome.error, None, "{:?}", outcome.error);
        assert_eq!(outcome.stats.files_created, 1);
        assert_eq!(outcome.stats.files_updated, 1);
        assert_eq!(outcome.stats.files_skipped, 1);
        assert_eq!(
            std::fs::read(destination.join("a/b/changed.txt")).unwrap(),
            b"new-content"
        );
        assert_eq!(
            std::fs::read(destination.join("a/b/fresh.txt")).unwrap(),
            b"fresh"
        );
        assert_eq!(
            std::fs::metadata(destination.join("a/b")).unwrap().mtime(),
            222
        );
        assert_eq!(
            std::fs::metadata(destination.join("a")).unwrap().mtime(),
            333
        );
        assert_eq!(
            std::fs::metadata(destination.join("a/b/fresh.txt"))
                .unwrap()
                .mtime(),
            std::fs::metadata(source.join("a/b/fresh.txt"))
                .unwrap()
                .mtime()
        );
    }

    #[tokio::test]
    async fn dry_run_counts_without_writing() {
        let source_dir = tempfile::tempdir().unwrap();
        let destination_dir = tempfile::tempdir().unwrap();
        std::fs::write(source_dir.path().join("new.txt"), b"new").unwrap();
        std::fs::write(source_dir.path().join("changed.txt"), b"new").unwrap();
        std::fs::write(destination_dir.path().join("changed.txt"), b"old").unwrap();
        std::fs::create_dir(source_dir.path().join("sub")).unwrap();
        std::fs::write(source_dir.path().join("sub/file.txt"), b"x").unwrap();
        let source = RootedFs::open_local_source_blocking(source_dir.path().to_path_buf()).unwrap();
        let destination = RootedFs::open(destination_dir.path().to_path_buf())
            .await
            .unwrap();
        let outcome = run_local(&source, &destination, options(true));
        assert_eq!(outcome.error, None, "{:?}", outcome.error);
        assert_eq!(outcome.stats.files_created, 2);
        assert_eq!(outcome.stats.files_updated, 1);
        assert_eq!(outcome.stats.bytes_would_add, 4);
        assert_eq!(outcome.stats.bytes_would_change, 3);
        assert!(!destination_dir.path().join("new.txt").exists());
        assert!(!destination_dir.path().join("sub").exists());
        assert_eq!(
            std::fs::read(destination_dir.path().join("changed.txt")).unwrap(),
            b"old"
        );
    }

    #[tokio::test]
    async fn late_unsupported_entry_keeps_earlier_published_work() {
        let source_dir = tempfile::tempdir().unwrap();
        let destination_dir = tempfile::tempdir().unwrap();
        std::fs::write(source_dir.path().join("a-first.txt"), b"published").unwrap();
        std::os::unix::fs::symlink("a-first.txt", source_dir.path().join("z-link")).unwrap();
        std::fs::write(destination_dir.path().join("keep.txt"), b"keep").unwrap();
        let source = RootedFs::open_local_source_blocking(source_dir.path().to_path_buf()).unwrap();
        let destination = RootedFs::open(destination_dir.path().to_path_buf())
            .await
            .unwrap();
        let outcome = run_local(&source, &destination, options(false));
        assert_eq!(
            outcome.error.as_ref().map(|error| error.path.as_path()),
            Some(Path::new("z-link"))
        );
        assert_eq!(
            std::fs::read(destination_dir.path().join("a-first.txt")).unwrap(),
            b"published"
        );
        assert_eq!(
            std::fs::read(destination_dir.path().join("keep.txt")).unwrap(),
            b"keep"
        );
        assert!(!destination_dir.path().join("z-link").exists());
    }

    #[tokio::test]
    async fn destination_symlink_leaf_is_not_followed_or_replaced() {
        let source_dir = tempfile::tempdir().unwrap();
        let destination_dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(source_dir.path().join("file.txt"), b"source").unwrap();
        std::fs::write(outside.path().join("victim.txt"), b"victim").unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("victim.txt"),
            destination_dir.path().join("file.txt"),
        )
        .unwrap();
        let source = RootedFs::open_local_source_blocking(source_dir.path().to_path_buf()).unwrap();
        let destination = RootedFs::open(destination_dir.path().to_path_buf())
            .await
            .unwrap();
        let outcome = run_local(&source, &destination, options(false));
        assert!(outcome.error.is_some());
        assert_eq!(
            std::fs::read(outside.path().join("victim.txt")).unwrap(),
            b"victim"
        );
        assert!(destination_dir
            .path()
            .join("file.txt")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
    }
}
