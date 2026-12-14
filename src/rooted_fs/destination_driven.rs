//! Destination-driven vertical slice for ordinary trees.
//!
//! The destination reconciles one directory at a time and publishes ready
//! work before later siblings are discovered. The source is accessed through
//! `SourceAccess`: a held-FD local source today, and a wire source for the
//! remote slice. Regular files and directories only; unsupported entries stop
//! admission after any already-published independent work.

use super::sys::{
    apply_fd_metadata, component_cstring, open_dir_at, open_file_at, stat_at_no_follow, stat_fd,
};
use super::{RootedFs, RootedFsError};
use crate::endpoint::publication::PublicationAdmission;
use crate::endpoint::ExpectedDestination;
use crate::engine::domain::{EntryIdentity, EntryKind, RelativePath, Timestamp};
use crate::engine::scan_sort::{NameSpool, SortBudget};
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

impl DestinationDrivenError {
    pub(crate) fn at(path: &Path, message: impl Into<String>) -> Self {
        Self {
            path: path.to_path_buf(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DestinationDrivenOutcome {
    pub stats: DestinationDrivenStats,
    pub error: Option<DestinationDrivenError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SliceKind {
    File,
    Directory,
    Symlink,
    Special,
}

#[derive(Clone)]
pub(crate) struct Observed {
    pub(crate) name: OsString,
    pub(crate) kind: SliceKind,
    pub(crate) size: u64,
    pub(crate) modified: Timestamp,
    pub(crate) mode: u32,
    pub(crate) identity: Option<EntryIdentity>,
    stat: libc::stat,
    stat_valid: bool,
}

impl Observed {
    pub(crate) fn remote(
        name: OsString,
        kind: SliceKind,
        size: u64,
        modified: Timestamp,
        mode: u32,
        identity: Option<EntryIdentity>,
    ) -> Self {
        Self {
            name,
            kind,
            size,
            modified,
            mode,
            identity,
            stat: unsafe { std::mem::zeroed() },
            stat_valid: false,
        }
    }
}

pub(crate) trait SourceInput {
    fn read_chunk(&mut self, buffer: &mut [u8]) -> Result<usize, DestinationDrivenError>;
    fn finish(&mut self, source: &Observed) -> Result<(), DestinationDrivenError>;
}

pub(crate) trait SourceAccess {
    type Dir;
    type Input: SourceInput;
    fn root_dir(&mut self) -> Result<Self::Dir, DestinationDrivenError>;
    fn list_dir(
        &mut self,
        rel: &Path,
        directory: &Self::Dir,
    ) -> Result<Vec<Observed>, DestinationDrivenError>;
    fn open_dir(
        &mut self,
        rel: &Path,
        parent: &Self::Dir,
        observed: &Observed,
    ) -> Result<Self::Dir, DestinationDrivenError>;
    fn open_file(
        &mut self,
        rel: &Path,
        parent: &Self::Dir,
        observed: &Observed,
    ) -> Result<Self::Input, DestinationDrivenError>;
    fn read_file_bytes(
        &mut self,
        rel: &Path,
        parent: &Self::Dir,
        observed: &Observed,
    ) -> Result<Vec<u8>, DestinationDrivenError> {
        let mut input = self.open_file(rel, parent, observed)?;
        let mut data = Vec::with_capacity(usize::try_from(observed.size).unwrap_or(0));
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let read = input.read_chunk(&mut buffer)?;
            if read == 0 {
                break;
            }
            data.extend_from_slice(&buffer[..read]);
            if data.len() as u64 > observed.size {
                return Err(DestinationDrivenError::at(
                    rel,
                    "source file grew during read",
                ));
            }
        }
        input.finish(observed)?;
        if data.len() as u64 != observed.size {
            return Err(DestinationDrivenError::at(
                rel,
                "source file changed during read",
            ));
        }
        Ok(data)
    }
    fn prefetch_files(&mut self, _files: &[(PathBuf, Observed)]) {}
}
fn outcome_error(message: impl Into<String>) -> DestinationDrivenOutcome {
    DestinationDrivenOutcome {
        stats: DestinationDrivenStats::default(),
        error: Some(DestinationDrivenError::at(Path::new(""), message)),
    }
}

pub(crate) fn run_local(
    source: &RootedFs,
    destination: &RootedFs,
    options: DestinationDrivenOptions,
) -> DestinationDrivenOutcome {
    let root_stat = match stat_fd(source.root_fd.as_raw_fd()) {
        Ok(stat) => stat,
        Err(error) => return outcome_error(format!("cannot inspect source root: {error}")),
    };
    if root_stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return outcome_error("destination-driven slice requires a source directory");
    }
    let root_fd = match source.root_fd.try_clone() {
        Ok(fd) => fd,
        Err(error) => return outcome_error(format!("cannot clone source root: {error}")),
    };
    let spool = match new_spool() {
        Ok(spool) => spool,
        Err(error) => return outcome_error(format!("cannot create name spool: {error}")),
    };
    let cancelled = options.cancelled.clone();
    let mut source_access = LocalSourceAccess {
        root_fd,
        spool,
        cancelled,
    };
    run_with_source(destination, options, &mut source_access)
}

pub(crate) fn run_with_source<S: SourceAccess>(
    destination: &RootedFs,
    options: DestinationDrivenOptions,
    source_access: &mut S,
) -> DestinationDrivenOutcome {
    let destination_stat = match stat_fd(destination.root_fd.as_raw_fd()) {
        Ok(stat) => stat,
        Err(error) => return outcome_error(format!("cannot inspect destination root: {error}")),
    };
    if destination_stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return outcome_error("destination-driven slice requires a destination directory");
    }
    let destination_fd = match destination.root_fd.try_clone() {
        Ok(fd) => fd,
        Err(error) => return outcome_error(format!("cannot clone destination root: {error}")),
    };
    let source_dir = match source_access.root_dir() {
        Ok(dir) => dir,
        Err(error) => {
            return DestinationDrivenOutcome {
                stats: DestinationDrivenStats::default(),
                error: Some(error),
            }
        }
    };
    let spool = match new_spool() {
        Ok(spool) => spool,
        Err(error) => return outcome_error(format!("cannot create name spool: {error}")),
    };
    let pool = JobPool::new(
        destination.clone(),
        options.preserve_times,
        options.cancelled.clone(),
    );
    let mut engine = Engine {
        source_access: &mut *source_access,
        destination,
        options,
        spool,
        stats: DestinationDrivenStats::default(),
        error: None,
        pool: Some(pool),
        next_job_id: 0,
        submitted: 0,
        received: 0,
        pending_finalize: Vec::new(),
        dir_entry_count: 0,
    };
    engine.process_directory(
        &source_dir,
        Some(&destination_fd),
        Path::new(""),
        None,
        None,
        false,
    );
    engine.finish_pool();
    let mut outcome = DestinationDrivenOutcome {
        stats: engine.stats.clone(),
        error: engine.error.clone(),
    };
    if outcome.error.is_none() && engine.options.cancelled.load(Ordering::Acquire) {
        outcome.error = Some(DestinationDrivenError::at(Path::new(""), "cancelled"));
    }
    if let Err(error) = destination.drain_staging_blocking() {
        if outcome.error.is_none() {
            outcome.error = Some(DestinationDrivenError::at(
                Path::new(""),
                format!("staging cleanup failed: {error}"),
            ));
        }
    }
    let _ = engine.spool.close();
    outcome
}

fn new_spool() -> io::Result<NameSpool> {
    let mut spool = NameSpool::new_in(SortBudget::default(), &std::env::temp_dir())?;
    spool.keep_small_runs_resident();
    Ok(spool)
}

fn sorted_names(
    spool: &mut NameSpool,
    directory: &OwnedFd,
    rel: &Path,
    cancelled: &AtomicBool,
) -> Result<Vec<OsString>, DestinationDrivenError> {
    let stream = DirectoryStream::open(directory.as_raw_fd()).map_err(|error| {
        DestinationDrivenError::at(rel, format!("cannot list directory: {error}"))
    })?;
    let run = spool
        .sort(stream, || cancelled.load(Ordering::Acquire))
        .map_err(|error| {
            DestinationDrivenError::at(rel, format!("cannot sort directory listing: {error}"))
        })?;
    let mut reader = spool.open(run).map_err(|error| {
        DestinationDrivenError::at(rel, format!("cannot open directory listing: {error}"))
    })?;
    let mut names = Vec::new();
    loop {
        match reader.next() {
            Ok(Some(name)) => names.push(name),
            Ok(None) => break,
            Err(error) => {
                let _ = spool.remove(run);
                return Err(DestinationDrivenError::at(
                    rel,
                    format!("cannot read directory listing: {error}"),
                ));
            }
        }
    }
    drop(reader);
    let _ = spool.remove(run);
    Ok(names)
}

fn observe(
    parent: &OwnedFd,
    name: &OsString,
    rel: &Path,
    is_source: bool,
) -> Result<Observed, DestinationDrivenError> {
    validate_relative_bounds(rel).map_err(|message| DestinationDrivenError::at(rel, message))?;
    let stat = stat_at_no_follow(parent.as_raw_fd(), name).map_err(|error| {
        DestinationDrivenError::at(rel, format!("cannot inspect entry: {error}"))
    })?;
    let kind = match stat.st_mode & libc::S_IFMT {
        libc::S_IFDIR => SliceKind::Directory,
        libc::S_IFREG => SliceKind::File,
        libc::S_IFLNK => SliceKind::Symlink,
        _ => SliceKind::Special,
    };
    let entry_kind = match kind {
        SliceKind::File => EntryKind::File,
        SliceKind::Directory => EntryKind::Directory,
        SliceKind::Symlink => EntryKind::Symlink,
        SliceKind::Special => EntryKind::File,
    };
    let identity = if kind == SliceKind::Special {
        None
    } else if is_source {
        crate::endpoint::source_identity::stat_identity(&stat, entry_kind)
    } else {
        crate::endpoint::local_identity::stat_identity(&stat, entry_kind)
    };
    let modified = Timestamp::new(
        stat.st_mtime as i64,
        u32::try_from(stat.st_mtime_nsec)
            .map_err(|_| DestinationDrivenError::at(rel, "timestamp nanoseconds out of range"))?,
    )
    .map_err(|_| DestinationDrivenError::at(rel, "timestamp out of range"))?;
    let size = u64::try_from(stat.st_size)
        .map_err(|_| DestinationDrivenError::at(rel, "negative entry size"))?;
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
        stat_valid: true,
    })
}

fn list_local(
    spool: &mut NameSpool,
    directory: &OwnedFd,
    rel: &Path,
    is_source: bool,
    cancelled: &AtomicBool,
) -> Result<Vec<Observed>, DestinationDrivenError> {
    let names = sorted_names(spool, directory, rel, cancelled)?;
    let mut entries = Vec::with_capacity(names.len());
    for name in &names {
        let child_rel = join_rel(rel, name);
        entries.push(observe(directory, name, &child_rel, is_source)?);
    }
    Ok(entries)
}

fn join_rel(rel: &Path, name: &OsStr) -> PathBuf {
    if rel.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        rel.join(name)
    }
}
struct LocalSourceAccess {
    root_fd: OwnedFd,
    spool: NameSpool,
    cancelled: Arc<AtomicBool>,
}

struct LocalInput {
    file: File,
    stat: libc::stat,
    identity: Option<EntryIdentity>,
    rel: PathBuf,
}

impl SourceInput for LocalInput {
    fn read_chunk(&mut self, buffer: &mut [u8]) -> Result<usize, DestinationDrivenError> {
        self.file.read(buffer).map_err(|error| {
            DestinationDrivenError::at(&self.rel, format!("cannot read source file: {error}"))
        })
    }
    fn finish(&mut self, source: &Observed) -> Result<(), DestinationDrivenError> {
        let finished = stat_fd(self.file.as_raw_fd()).map_err(|error| {
            DestinationDrivenError::at(&self.rel, format!("cannot verify source file: {error}"))
        })?;
        if !same_file_version(&finished, &self.stat) {
            return Err(DestinationDrivenError::at(
                &self.rel,
                "source file changed during read",
            ));
        }
        if let Some(expected) = source.identity {
            let actual =
                crate::endpoint::source_identity::stat_identity(&finished, EntryKind::File);
            if actual != Some(expected) {
                return Err(DestinationDrivenError::at(
                    &self.rel,
                    "source file changed during read",
                ));
            }
        }
        let _ = self.identity;
        Ok(())
    }
}

impl SourceAccess for LocalSourceAccess {
    type Dir = OwnedFd;
    type Input = LocalInput;
    fn root_dir(&mut self) -> Result<Self::Dir, DestinationDrivenError> {
        self.root_fd.try_clone().map_err(|error| {
            DestinationDrivenError::at(Path::new(""), format!("cannot clone source root: {error}"))
        })
    }
    fn list_dir(
        &mut self,
        rel: &Path,
        directory: &Self::Dir,
    ) -> Result<Vec<Observed>, DestinationDrivenError> {
        list_local(&mut self.spool, directory, rel, true, &self.cancelled)
    }
    fn open_dir(
        &mut self,
        rel: &Path,
        parent: &Self::Dir,
        observed: &Observed,
    ) -> Result<Self::Dir, DestinationDrivenError> {
        let fd = open_dir_at(parent.as_raw_fd(), &observed.name).map_err(|error| {
            DestinationDrivenError::at(rel, format!("cannot open source directory: {error}"))
        })?;
        let stat = stat_fd(fd.as_raw_fd()).map_err(|error| {
            DestinationDrivenError::at(rel, format!("cannot verify source directory: {error}"))
        })?;
        if observed.stat_valid
            && (!same_inode(&stat, &observed.stat) || stat.st_mode & libc::S_IFMT != libc::S_IFDIR)
        {
            return Err(DestinationDrivenError::at(
                rel,
                "source directory changed during traversal",
            ));
        }
        Ok(fd)
    }
    fn open_file(
        &mut self,
        rel: &Path,
        parent: &Self::Dir,
        observed: &Observed,
    ) -> Result<Self::Input, DestinationDrivenError> {
        let file = open_file_at(parent.as_raw_fd(), &observed.name).map_err(|error| {
            DestinationDrivenError::at(rel, format!("cannot open source file: {error}"))
        })?;
        let stat = stat_fd(file.as_raw_fd()).map_err(|error| {
            DestinationDrivenError::at(rel, format!("cannot verify source file: {error}"))
        })?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFREG
            || (observed.stat_valid && !same_file_version(&stat, &observed.stat))
        {
            return Err(DestinationDrivenError::at(
                rel,
                "source file changed before read",
            ));
        }
        if let Some(expected) = observed.identity {
            if crate::endpoint::source_identity::stat_identity(&stat, EntryKind::File)
                != Some(expected)
            {
                return Err(DestinationDrivenError::at(
                    rel,
                    "source file changed before read",
                ));
            }
        }
        Ok(LocalInput {
            file,
            stat,
            identity: observed.identity,
            rel: rel.to_path_buf(),
        })
    }
}
const BATCH_MAX_FILE_BYTES: u64 = 1024 * 1024;

struct BatchJob {
    id: u64,
    rel: PathBuf,
    source: Observed,
    destination: Option<Observed>,
    data: Vec<u8>,
}

struct JobResult {
    #[allow(dead_code)]
    id: u64,
    outcome: Result<(bool, u64), DestinationDrivenError>,
}

struct JobPool {
    sender: Option<std::sync::mpsc::SyncSender<BatchJob>>,
    results: Arc<std::sync::Mutex<std::sync::mpsc::Receiver<JobResult>>>,
    stop: Arc<AtomicBool>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl JobPool {
    fn new(destination: RootedFs, preserve_times: bool, cancelled: Arc<AtomicBool>) -> Self {
        let worker_count = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 4);
        let (sender, receiver) = std::sync::mpsc::sync_channel::<BatchJob>(16);
        let receiver = Arc::new(std::sync::Mutex::new(receiver));
        let (result_sender, results) = std::sync::mpsc::channel::<JobResult>();
        let stop = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        for _ in 0..worker_count {
            let receiver = Arc::clone(&receiver);
            let result_sender = result_sender.clone();
            let stop = Arc::clone(&stop);
            let cancelled = Arc::clone(&cancelled);
            let destination = destination.clone();
            workers.push(std::thread::spawn(move || loop {
                let job = {
                    let lock = receiver.lock().unwrap();
                    lock.recv()
                };
                let Ok(job) = job else { break };
                let id = job.id;
                let outcome = if stop.load(Ordering::Acquire) || cancelled.load(Ordering::Acquire) {
                    Err(DestinationDrivenError::at(&job.rel, "cancelled"))
                } else {
                    let outcome = copy_job(&destination, preserve_times, &job);
                    if outcome.is_err() {
                        stop.store(true, Ordering::Release);
                    }
                    outcome
                };
                if result_sender.send(JobResult { id, outcome }).is_err() {
                    break;
                }
            }));
        }
        drop(result_sender);
        Self {
            sender: Some(sender),
            results: Arc::new(std::sync::Mutex::new(results)),
            stop,
            workers,
        }
    }
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }
}

impl Drop for JobPool {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.sender.take();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn copy_job(
    destination: &RootedFs,
    preserve_times: bool,
    job: &BatchJob,
) -> Result<(bool, u64), DestinationDrivenError> {
    let rel = &job.rel;
    let relative = RelativePath::new(rel.clone()).map_err(|error| {
        DestinationDrivenError::at(rel, format!("invalid destination path: {error}"))
    })?;
    let expected = match &job.destination {
        None => ExpectedDestination::Absent,
        Some(observed) => match observed.identity {
            Some(identity) => ExpectedDestination::Unchanged(identity),
            None => {
                return Err(DestinationDrivenError::at(
                    rel,
                    "destination file has no identity for staged replacement",
                ))
            }
        },
    };
    let mut staged = destination
        .begin_staged_file_with_expectation_blocking(&relative, expected)
        .map_err(|error| DestinationDrivenError::at(rel, error.to_string()))?;
    let prepare = (|| -> Result<(), DestinationDrivenError> {
        staged
            .file_mut()
            .write_all(&job.data)
            .map_err(|error| DestinationDrivenError::at(rel, error.to_string()))?;
        let modified = if preserve_times {
            Some(job.source.modified)
        } else {
            None
        };
        staged
            .apply_metadata_blocking(Some(job.source.mode), modified)
            .map_err(|error| DestinationDrivenError::at(rel, error.to_string()))?;
        let staged_hash = staged
            .staged_hash_blocking()
            .map_err(|error| DestinationDrivenError::at(rel, error.to_string()))?;
        if staged_hash != blake3::hash(&job.data) {
            return Err(DestinationDrivenError::at(
                rel,
                "staged file digest mismatch",
            ));
        }
        Ok(())
    })();
    match prepare {
        Ok(()) => match staged.commit_finalized_blocking(&PublicationAdmission::default()) {
            Ok(_) => Ok((job.destination.is_none(), job.data.len() as u64)),
            Err(error) => Err(DestinationDrivenError::at(rel, error.to_string())),
        },
        Err(error) => {
            let _ = staged.abort();
            Err(error)
        }
    }
}

struct PendingFinalize {
    fd: OwnedFd,
    rel: PathBuf,
    source: Option<Observed>,
    destination: Option<Observed>,
    created: bool,
}

struct Engine<'a, S: SourceAccess> {
    source_access: &'a mut S,
    destination: &'a RootedFs,
    options: DestinationDrivenOptions,
    spool: NameSpool,
    stats: DestinationDrivenStats,
    error: Option<DestinationDrivenError>,
    pool: Option<JobPool>,
    next_job_id: u64,
    submitted: usize,
    received: usize,
    pending_finalize: Vec<PendingFinalize>,
    dir_entry_count: usize,
}

impl<'a, S: SourceAccess> Engine<'a, S> {
    fn fail(&mut self, path: &Path, message: impl Into<String>) -> bool {
        if self.error.is_none() {
            self.error = Some(DestinationDrivenError::at(path, message));
        }
        false
    }
    fn fail_error(&mut self, error: DestinationDrivenError) -> bool {
        if self.error.is_none() {
            self.error = Some(error);
        }
        false
    }
    fn cancelled(&self) -> bool {
        self.options.cancelled.load(Ordering::Acquire)
    }
    fn check_cancelled(&mut self, path: &Path) -> bool {
        if self.cancelled() {
            self.fail(path, "cancelled")
        } else {
            true
        }
    }
    fn record_result(&mut self, outcome: Result<(bool, u64), DestinationDrivenError>) -> bool {
        match outcome {
            Ok((created, bytes)) => {
                if created {
                    self.stats.files_created = self.stats.files_created.saturating_add(1);
                } else {
                    self.stats.files_updated = self.stats.files_updated.saturating_add(1);
                }
                self.stats.bytes_transferred = self.stats.bytes_transferred.saturating_add(bytes);
                true
            }
            Err(error) => self.fail_error(error),
        }
    }
    fn submit_job(&mut self, mut job: BatchJob) -> bool {
        let Some(pool) = self.pool.as_ref() else {
            let outcome = copy_job(self.destination, self.options.preserve_times, &job);
            return self.record_result(outcome);
        };
        let sender = pool.sender.as_ref().expect("pool sender").clone();
        let results = Arc::clone(&pool.results);
        job.id = self.next_job_id;
        self.next_job_id = self.next_job_id.saturating_add(1);
        self.submitted = self.submitted.saturating_add(1);
        if sender.send(job).is_err() {
            return self.fail(Path::new(""), "publication worker pool closed");
        }
        self.drain_results_with(results, false)
    }
    fn drain_results(&mut self, blocking: bool) -> bool {
        let Some(pool) = self.pool.as_ref() else {
            return true;
        };
        let results = Arc::clone(&pool.results);
        self.drain_results_with(results, blocking)
    }
    fn drain_results_with(
        &mut self,
        results: Arc<std::sync::Mutex<std::sync::mpsc::Receiver<JobResult>>>,
        blocking: bool,
    ) -> bool {
        loop {
            if self.received >= self.submitted {
                break;
            }
            let next = {
                let lock = results.lock().unwrap();
                if blocking {
                    lock.recv().map_err(|_| true)
                } else {
                    match lock.try_recv() {
                        Ok(result) => Ok(result),
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(true),
                    }
                }
            };
            match next {
                Ok(result) => {
                    self.received = self.received.saturating_add(1);
                    let _ = self.record_result(result.outcome);
                }
                Err(_) => return self.fail(Path::new(""), "publication worker pool closed"),
            }
        }
        self.error.is_none()
    }
    fn finish_pool(&mut self) -> bool {
        if self.pool.is_some() && !self.drain_results(true) {
            return false;
        }
        if self.error.is_some() {
            return false;
        }
        let pending = std::mem::take(&mut self.pending_finalize);
        for item in pending {
            if !self.finalize_directory(
                Some(&item.fd),
                &item.rel,
                item.source.as_ref(),
                item.destination.as_ref(),
                item.created,
            ) {
                return false;
            }
        }
        self.error.is_none()
    }

    fn process_directory(
        &mut self,
        source_dir: &S::Dir,
        destination_fd: Option<&OwnedFd>,
        rel: &Path,
        source_obs: Option<&Observed>,
        destination_obs: Option<&Observed>,
        destination_created: bool,
    ) -> bool {
        if !self.check_cancelled(rel) {
            return false;
        }
        let source_entries = match self.source_access.list_dir(rel, source_dir) {
            Ok(entries) => entries,
            Err(error) => return self.fail_error(error),
        };
        let destination_entries = match destination_fd {
            Some(fd) => {
                match list_local(&mut self.spool, fd, rel, false, &self.options.cancelled) {
                    Ok(entries) => entries,
                    Err(error) => return self.fail_error(error),
                }
            }
            None => Vec::new(),
        };
        let previous_dir_entry_count = self.dir_entry_count;
        let own_dir_entry_count = source_entries.len();
        self.dir_entry_count = own_dir_entry_count;
        if !self.options.dry_run {
            let mut candidates: Vec<(PathBuf, Observed)> = Vec::new();
            let mut destination_pointer = 0usize;
            for source in &source_entries {
                while destination_pointer < destination_entries.len()
                    && destination_entries[destination_pointer]
                        .name
                        .as_os_str()
                        .as_bytes()
                        < source.name.as_os_str().as_bytes()
                {
                    destination_pointer += 1;
                }
                let destination = destination_entries
                    .get(destination_pointer)
                    .filter(|destination| destination.name == source.name);
                if source.kind != SliceKind::File || source.size > BATCH_MAX_FILE_BYTES {
                    continue;
                }
                if self.options.existing_only && destination.is_none() {
                    continue;
                }
                if self.options.ignore_existing && destination.is_some() {
                    continue;
                }
                if self.options.update_only {
                    if let Some(destination) = destination {
                        if destination.modified > source.modified {
                            continue;
                        }
                    }
                }
                if let Some(destination) = destination {
                    if destination.kind != SliceKind::File {
                        continue;
                    }
                    let mode_differs =
                        self.options.preserve_permissions && destination.mode != source.mode;
                    if !mode_differs && self.quick_equal(source, Some(destination)) {
                        continue;
                    }
                }
                candidates.push((join_rel(rel, &source.name), source.clone()));
            }
            if !candidates.is_empty() {
                self.source_access.prefetch_files(&candidates);
            }
        }
        let mut source_index = 0usize;
        let mut destination_index = 0usize;
        while source_index < source_entries.len() || destination_index < destination_entries.len() {
            if self.error.is_some() || !self.check_cancelled(rel) {
                break;
            }
            let source_entry = source_entries.get(source_index).cloned();
            let destination_entry = destination_entries.get(destination_index).cloned();
            let take_source = match (&source_entry, &destination_entry) {
                (Some(source), Some(destination)) => {
                    source.name.as_os_str().as_bytes() <= destination.name.as_os_str().as_bytes()
                }
                (Some(_), None) => true,
                _ => false,
            };
            let take_destination = match (&source_entry, &destination_entry) {
                (Some(source), Some(destination)) => {
                    destination.name.as_os_str().as_bytes() <= source.name.as_os_str().as_bytes()
                }
                (None, Some(_)) => true,
                _ => false,
            };
            if take_source {
                source_index += 1;
            }
            if take_destination {
                destination_index += 1;
            }
            let name = source_entry
                .as_ref()
                .map(|entry| entry.name.clone())
                .or_else(|| destination_entry.as_ref().map(|entry| entry.name.clone()))
                .expect("merge produced a name");
            let child_rel = join_rel(rel, &name);
            let source_entry = if take_source { source_entry } else { None };
            let destination_entry = if take_destination {
                destination_entry
            } else {
                None
            };
            if !self.handle_entry(
                source_dir,
                destination_fd,
                &child_rel,
                source_entry,
                destination_entry,
            ) {
                break;
            }
        }
        self.dir_entry_count = previous_dir_entry_count;
        if self.error.is_some() {
            return false;
        }
        if own_dir_entry_count < 32 {
            return self.finalize_directory(
                destination_fd,
                rel,
                source_obs,
                destination_obs,
                destination_created,
            );
        }
        if !rel.as_os_str().is_empty() {
            if let Some(destination_fd) = destination_fd {
                match destination_fd.try_clone() {
                    Ok(fd) => self.pending_finalize.push(PendingFinalize {
                        fd,
                        rel: rel.to_path_buf(),
                        source: source_obs.cloned(),
                        destination: destination_obs.cloned(),
                        created: destination_created,
                    }),
                    Err(error) => {
                        return self.fail(
                            rel,
                            format!("cannot clone directory for finalization: {error}"),
                        )
                    }
                }
            }
        }
        true
    }
}
impl<'a, S: SourceAccess> Engine<'a, S> {
    fn handle_entry(
        &mut self,
        source_dir: &S::Dir,
        destination_fd: Option<&OwnedFd>,
        rel: &Path,
        source: Option<Observed>,
        destination: Option<Observed>,
    ) -> bool {
        let Some(source) = source else { return true };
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
                let child_source_dir = match self.source_access.open_dir(rel, source_dir, &source) {
                    Ok(dir) => dir,
                    Err(error) => return self.fail_error(error),
                };
                match destination_fd {
                    None => {
                        self.stats.dirs_created = self.stats.dirs_created.saturating_add(1);
                        self.process_directory(
                            &child_source_dir,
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
                                &child_source_dir,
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
                                    &child_source_dir,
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
                                Err(error) => return self.fail_error(error),
                            };
                            self.process_directory(
                                &child_source_dir,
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
                let Some(_parent_destination_fd) = destination_fd else {
                    return self.fail(rel, "destination parent is missing during publication");
                };
                if source.size <= BATCH_MAX_FILE_BYTES && self.dir_entry_count >= 32 {
                    if self.pool.as_ref().is_some_and(|pool| pool.stopped()) {
                        return self.fail(rel, "cancelled");
                    }
                    match self.source_access.read_file_bytes(rel, source_dir, &source) {
                        Ok(data) => self.submit_job(BatchJob {
                            id: 0,
                            rel: rel.to_path_buf(),
                            source,
                            destination,
                            data,
                        }),
                        Err(error) => self.fail_error(error),
                    }
                } else {
                    self.copy_file(source_dir, &source, destination.as_ref(), rel)
                }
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
impl<'a, S: SourceAccess> Engine<'a, S> {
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
        let component = component_cstring(name).map_err(|error| {
            DestinationDrivenError::at(rel, format!("invalid directory name: {error}"))
        })?;
        let result = unsafe { libc::mkdirat(parent.as_raw_fd(), component.as_ptr(), 0o777) };
        if result != 0 {
            return Err(DestinationDrivenError::at(
                rel,
                format!(
                    "cannot create destination directory: {}",
                    io::Error::last_os_error()
                ),
            ));
        }
        let fd = open_dir_at(parent.as_raw_fd(), name).map_err(|error| {
            DestinationDrivenError::at(rel, format!("cannot open created directory: {error}"))
        })?;
        let stat = stat_fd(fd.as_raw_fd()).map_err(|error| {
            DestinationDrivenError::at(rel, format!("cannot inspect created directory: {error}"))
        })?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(DestinationDrivenError::at(
                rel,
                "created destination entry is not a directory",
            ));
        }
        Ok(fd)
    }
    fn finalize_directory(
        &mut self,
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
            Err(error) => self.fail(rel, error.to_string()),
        }
    }
}

impl<'a, S: SourceAccess> Engine<'a, S> {
    fn copy_file(
        &mut self,
        source_dir: &S::Dir,
        source: &Observed,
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
            Err(error) => return self.fail(rel, error.to_string()),
        };
        let mut input = match self.source_access.open_file(rel, source_dir, source) {
            Ok(input) => input,
            Err(error) => {
                let _ = staged.abort();
                return self.fail_error(error);
            }
        };
        match self.copy_into_stage(&mut staged, &mut input, source, rel) {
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
                    Err(error) => self.fail(rel, error.to_string()),
                }
            }
            Err(error) => {
                let abort_error = staged.abort().err().map(|error| error.to_string());
                match abort_error {
                    Some(abort_error) => self.fail(
                        rel,
                        format!("{}; abort failed: {abort_error}", error.message),
                    ),
                    None => self.fail_error(error),
                }
            }
        }
    }
    fn copy_into_stage(
        &self,
        staged: &mut crate::rooted_fs::RootedStagedFile,
        input: &mut S::Input,
        source: &Observed,
        rel: &Path,
    ) -> Result<u64, DestinationDrivenError> {
        let rooted = |error: RootedFsError| DestinationDrivenError::at(rel, error.to_string());
        let mut hasher = blake3::Hasher::new();
        let mut buffer = vec![0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            if self.cancelled() {
                return Err(DestinationDrivenError::at(rel, "cancelled"));
            }
            let read = input.read_chunk(&mut buffer)?;
            if read == 0 {
                break;
            }
            let chunk = &buffer[..read];
            hasher.update(chunk);
            staged
                .file_mut()
                .write_all(chunk)
                .map_err(|error| rooted(RootedFsError::Io(error)))?;
            total = total
                .checked_add(read as u64)
                .ok_or_else(|| DestinationDrivenError::at(rel, "file size overflow"))?;
        }
        input.finish(source)?;
        if total != source.size {
            return Err(DestinationDrivenError::at(
                rel,
                "source file changed during read",
            ));
        }
        let modified = if self.options.preserve_times {
            Some(source.modified)
        } else {
            None
        };
        staged
            .apply_metadata_blocking(Some(source.mode), modified)
            .map_err(rooted)?;
        let staged_hash = staged.staged_hash_blocking().map_err(rooted)?;
        if staged_hash != hasher.finalize() {
            return Err(DestinationDrivenError::at(
                rel,
                "staged file digest mismatch",
            ));
        }
        Ok(total)
    }
}
pub(crate) fn enable_shared_staging(root: &mut RootedFs) {
    root.verify_destination_address = true;
    root.staging_pool = Some(Arc::default());
}

pub(crate) fn open_destination_blocking(path: PathBuf) -> Result<RootedFs, RootedFsError> {
    RootedFs::open_blocking(path)
}

fn collect_names(directory: &OwnedFd) -> io::Result<Vec<OsString>> {
    let mut names: Vec<OsString> =
        DirectoryStream::open(directory.as_raw_fd())?.collect::<io::Result<Vec<_>>>()?;
    names.sort_unstable();
    Ok(names)
}

fn open_directory_chain(root: &RootedFs, rel: &Path) -> Result<OwnedFd, DestinationDrivenError> {
    let mut fd = root.root_fd.try_clone().map_err(|error| {
        DestinationDrivenError::at(rel, format!("cannot clone root directory: {error}"))
    })?;
    for component in rel.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(DestinationDrivenError::at(rel, "invalid directory path"));
        };
        fd = open_dir_at(fd.as_raw_fd(), name).map_err(|error| {
            DestinationDrivenError::at(rel, format!("cannot open directory: {error}"))
        })?;
        let stat = stat_fd(fd.as_raw_fd()).map_err(|error| {
            DestinationDrivenError::at(rel, format!("cannot verify directory: {error}"))
        })?;
        if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(DestinationDrivenError::at(
                rel,
                "path component is not a directory",
            ));
        }
    }
    Ok(fd)
}

pub(crate) fn list_immediate(
    root: &RootedFs,
    rel: &Path,
) -> Result<Vec<Observed>, DestinationDrivenError> {
    let directory = open_directory_chain(root, rel)?;
    let names = collect_names(&directory).map_err(|error| {
        DestinationDrivenError::at(rel, format!("cannot list directory: {error}"))
    })?;
    let mut entries = Vec::with_capacity(names.len());
    for name in &names {
        entries.push(observe(&directory, name, &join_rel(rel, name), true)?);
    }
    Ok(entries)
}

pub(crate) fn open_immediate(root: &RootedFs, rel: &Path) -> Result<File, DestinationDrivenError> {
    let parent_rel = rel.parent().unwrap_or(Path::new(""));
    let name = rel
        .file_name()
        .ok_or_else(|| DestinationDrivenError::at(rel, "invalid file path"))?;
    let parent = open_directory_chain(root, parent_rel)?;
    let file = open_file_at(parent.as_raw_fd(), name)
        .map_err(|error| DestinationDrivenError::at(rel, format!("cannot open file: {error}")))?;
    if !file
        .metadata()
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
    {
        return Err(DestinationDrivenError::at(
            rel,
            "path is not a regular file",
        ));
    }
    Ok(file)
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
    (timestamp_ns(left) - timestamp_ns(right)).abs() <= i128::from(window_seconds) * 1_000_000_000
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
            Some(Path::new("z-link")),
            "{:?}",
            outcome.error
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
