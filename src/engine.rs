//! Clean-slate destination-driven sync core.
//!
//! The destination reconciles one directory at a time: list both
//! sides, merge by name, publish ready files immediately (staged
//! rename in the destination directory), and apply directory
//! metadata postorder. The source side is a `SourceAccess` (local
//! filesystem or remote wire); the destination is always local to
//! the process running this engine. A late error stops admission
//! but keeps already-published independent work. See
//! `docs/clean-slate.md` for the milestone plan.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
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
        write!(formatter, "{}: {}", self.path.display(), self.message)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub stats: Stats,
    pub error: Option<SyncError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Directory,
    Symlink,
    Special,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observed {
    pub name: OsString,
    pub kind: Kind,
    pub size: u64,
    pub modified_seconds: i64,
    pub modified_nanoseconds: u32,
    pub mode: u32,
    pub nlink: u64,
    pub xattrs: Vec<(OsString, Vec<u8>)>,
    pub identity: Option<[u8; 32]>,
}

impl Observed {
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
            (
                -(duration.as_secs() as i64) - 1,
                1_000_000_000u32.saturating_sub(duration.subsec_nanos()),
            )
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

pub fn metadata_identity(meta: &fs::Metadata) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&meta.dev().to_le_bytes());
    hasher.update(&meta.ino().to_le_bytes());
    *hasher.finalize().as_bytes()
}

pub const DELTA_MIN_BYTES: u64 = 1024 * 1024;

pub trait SourceInput {
    fn read_chunk(&mut self, buffer: &mut [u8]) -> Result<usize, SyncError>;
    fn finish(&mut self, observed: &Observed) -> Result<(), SyncError>;
}

pub trait SourceAccess {
    fn list_dir(&mut self, rel: &Path) -> Result<Vec<Observed>, SyncError>;
    fn open_file(
        &mut self,
        rel: &Path,
        observed: &Observed,
    ) -> Result<Box<dyn SourceInput>, SyncError>;
    fn read_link(&mut self, rel: &Path) -> Result<PathBuf, SyncError>;
    fn remove_source_file(&mut self, _rel: &Path) -> Result<(), SyncError> {
        Ok(())
    }
    fn try_delta(
        &mut self,
        _rel: &Path,
        _observed: &Observed,
        _dest_path: &Path,
        _stage: &mut File,
    ) -> Option<Result<u64, SyncError>> {
        None
    }
}

pub fn read_xattrs(path: &Path) -> Vec<(OsString, Vec<u8>)> {
    let mut out = Vec::new();
    if let Ok(names) = xattr::list(path) {
        for name in names {
            if let Ok(Some(value)) = xattr::get(path, &name) {
                out.push((name, value));
            }
        }
    }
    out
}

/// POSIX ACLs ride as the `system.posix_acl_*` pseudo-xattrs on
/// Linux. Other platforms either expose no such names (reads fail
/// and are skipped) or use a different store this build does not
/// translate.
pub const ACL_XATTR_NAMES: [&str; 2] = ["system.posix_acl_access", "system.posix_acl_default"];

pub fn read_acls(path: &Path) -> Vec<(OsString, Vec<u8>)> {
    let mut out = Vec::new();
    for name in ACL_XATTR_NAMES {
        if let Ok(Some(value)) = xattr::get(path, name) {
            out.push((OsString::from(name), value));
        }
    }
    out
}

fn read_xattrs_and_acls(
    path: &Path,
    preserve_xattrs: bool,
    preserve_acls: bool,
) -> Vec<(OsString, Vec<u8>)> {
    let mut out = Vec::new();
    if preserve_xattrs {
        out.extend(read_xattrs(path));
    }
    if preserve_acls {
        for (name, value) in read_acls(path) {
            if !out.iter().any(|(existing, _)| existing == &name) {
                out.push((name, value));
            }
        }
    }
    out
}

pub fn list_immediate(
    root: &Path,
    rel: &Path,
    preserve_xattrs: bool,
    preserve_acls: bool,
) -> Result<Vec<Observed>, SyncError> {
    let dir = root.join(rel);
    let read = fs::read_dir(&dir)
        .map_err(|error| SyncError::at(rel, format!("cannot list directory: {error}")))?;
    let mut entries = Vec::new();
    for entry in read {
        let entry = entry
            .map_err(|error| SyncError::at(rel, format!("cannot read directory entry: {error}")))?;
        let meta = fs::symlink_metadata(entry.path()).map_err(|error| {
            SyncError::at(
                rel,
                format!(
                    "cannot inspect entry {}: {error}",
                    entry.file_name().to_string_lossy()
                ),
            )
        })?;
        let mut observed = Observed::from_metadata(entry.file_name(), &meta);
        if (preserve_xattrs || preserve_acls)
            && matches!(observed.kind, Kind::File | Kind::Directory)
        {
            observed.xattrs = read_xattrs_and_acls(&entry.path(), preserve_xattrs, preserve_acls);
        }
        entries.push(observed);
    }
    entries.sort_by(|left, right| left.name.as_bytes().cmp(right.name.as_bytes()));
    Ok(entries)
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
    root: PathBuf,
    preserve_xattrs: bool,
    preserve_acls: bool,
}

impl LocalAccess {
    pub fn new(root: &Path, preserve_xattrs: bool) -> Self {
        Self::with_acls(root, preserve_xattrs, false)
    }

    pub fn with_acls(root: &Path, preserve_xattrs: bool, preserve_acls: bool) -> Self {
        Self {
            root: root.to_path_buf(),
            preserve_xattrs,
            preserve_acls,
        }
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
        list_immediate(&self.root, rel, self.preserve_xattrs, self.preserve_acls)
    }
    fn open_file(
        &mut self,
        rel: &Path,
        _observed: &Observed,
    ) -> Result<Box<dyn SourceInput>, SyncError> {
        let path = self.root.join(rel);
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|error| SyncError::at(rel, format!("cannot open source file: {error}")))?;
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
    fn try_delta(
        &mut self,
        rel: &Path,
        observed: &Observed,
        dest_path: &Path,
        stage: &mut File,
    ) -> Option<Result<u64, SyncError>> {
        let mut dest = File::open(dest_path).ok()?;
        let dest_meta = dest.metadata().ok()?;
        if !dest_meta.is_file() || dest_meta.len() == 0 {
            return None;
        }
        let source_path = self.root.join(rel);
        let mut source_file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&source_path)
            .ok()?;
        let before = source_file.metadata().ok()?;
        if before.len() != observed.size || observed.size > 256 * 1024 * 1024 {
            return None;
        }
        let mut source_data = Vec::with_capacity(observed.size as usize);
        if source_file.read_to_end(&mut source_data).is_err() {
            return None;
        }
        let after = match source_file.metadata() {
            Ok(meta) => meta,
            Err(_) => {
                return Some(Err(SyncError::at(rel, "source file changed during read")));
            }
        };
        if after.dev() != before.dev()
            || after.ino() != before.ino()
            || after.len() != before.len()
            || after.modified().ok() != before.modified().ok()
        {
            return Some(Err(SyncError::at(rel, "source file changed during read")));
        }
        Some(delta_write(
            &mut dest,
            dest_meta.len(),
            &source_data,
            stage,
            rel,
        ))
    }
    fn remove_source_file(&mut self, rel: &Path) -> Result<(), SyncError> {
        let path = self.root.join(rel);
        let meta = fs::symlink_metadata(&path)
            .map_err(|error| SyncError::at(rel, format!("cannot inspect source file: {error}")))?;
        if meta.is_dir() {
            return Err(SyncError::at(
                rel,
                "refusing to remove a directory as a source file",
            ));
        }
        fs::remove_file(&path)
            .map_err(|error| SyncError::at(rel, format!("cannot remove source file: {error}")))
    }
    fn read_link(&mut self, rel: &Path) -> Result<PathBuf, SyncError> {
        fs::read_link(self.root.join(rel))
            .map_err(|error| SyncError::at(rel, format!("cannot read symlink target: {error}")))
    }
}

/// Local-to-local sync. With `contents`, children of `source` land
/// in `destination`; otherwise `destination` gains a child named
/// after `source`'s final component.
pub fn sync(source: &Path, destination: &Path, contents: bool, options: Options) -> Outcome {
    let mut engine = Engine::new_placeholder();
    let root_destination = if contents {
        destination.to_path_buf()
    } else {
        match source.file_name() {
            Some(name) => destination.join(name),
            None => {
                engine.fail(source, "source has no final component");
                return engine.outcome();
            }
        }
    };
    let source_meta = match fs::symlink_metadata(source) {
        Ok(meta) => meta,
        Err(error) => {
            engine.fail_io(source, "cannot inspect source root", &error);
            return engine.outcome();
        }
    };
    if source_meta.file_type().is_symlink() {
        engine.fail(source, "source root is a symlink");
        return engine.outcome();
    }
    if !source_meta.is_dir() {
        engine.fail(source, "source root is not a directory");
        return engine.outcome();
    }
    let mut root_observed = Observed::from_metadata(OsString::new(), &source_meta);
    if options.preserve_xattrs || options.preserve_acls {
        root_observed.xattrs =
            read_xattrs_and_acls(source, options.preserve_xattrs, options.preserve_acls);
    }
    drop(engine);
    let mut access = LocalAccess::with_acls(source, options.preserve_xattrs, options.preserve_acls);
    run_with_source(&mut access, &root_destination, Some(root_observed), options)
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

/// Run the engine starting at `rel` inside the source (used for
/// directory operands without a trailing slash over the wire).
pub fn run_remote_path(
    access: &mut dyn SourceAccess,
    dest_root: &Path,
    rel: &Path,
    source_observed: Option<Observed>,
    options: Options,
) -> Outcome {
    run_with_source_at(access, dest_root, rel, source_observed, options)
}

fn run_with_source_at(
    access: &mut dyn SourceAccess,
    dest_root: &Path,
    rel: &Path,
    root_observed: Option<Observed>,
    options: Options,
) -> Outcome {
    let mut engine = Engine {
        access,
        options,
        stats: Stats::default(),
        error: None,
        stage_counter: AtomicU64::new(0),
        hardlinks: HashMap::new(),
        dest_root: dest_root.to_path_buf(),
    };
    if !engine.ensure_dest_root(dest_root) {
        return engine.outcome();
    }
    let dest_root_observed = fs::symlink_metadata(dest_root)
        .map(|meta| Observed::from_metadata(OsString::new(), &meta))
        .ok();
    if engine.options.delete {
        if let Some(max) = engine.options.max_delete {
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
    engine.process_directory(
        rel,
        dest_root,
        root_observed.as_ref(),
        dest_root_observed.as_ref(),
    );
    engine.outcome()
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
    let entries = match access.list_dir(Path::new("")) {
        Ok(entries) => entries,
        Err(error) => return error_outcome(error),
    };
    let Some(source_obs) = entries
        .iter()
        .find(|entry| entry.name == file_name)
        .cloned()
    else {
        return error_outcome(SyncError::at(rel, "source entry not found"));
    };
    run_single_file_with_obs(access, dest_root, file_name, dest_name, source_obs, options)
}

fn run_single_file_with_obs(
    access: &mut dyn SourceAccess,
    dest_root: &Path,
    file_name: &OsStr,
    dest_name: Option<&OsStr>,
    source_obs: Observed,
    options: Options,
) -> Outcome {
    let mut engine = Engine {
        access,
        options,
        stats: Stats::default(),
        error: None,
        stage_counter: AtomicU64::new(0),
        hardlinks: HashMap::new(),
        dest_root: dest_root.to_path_buf(),
    };
    if !engine.ensure_dest_root(dest_root) {
        return engine.outcome();
    }
    let rel = Path::new(file_name);
    if engine.excluded(rel, false) {
        engine.stats.files_skipped = engine.stats.files_skipped.saturating_add(1);
        return engine.outcome();
    }
    let dest_path = dest_root.join(dest_name.unwrap_or(file_name));
    let dest_obs = fs::symlink_metadata(&dest_path)
        .map(|meta| Observed::from_metadata(OsString::new(), &meta))
        .ok();
    match source_obs.kind {
        Kind::File => {
            engine.handle_file(rel, &dest_path, &source_obs, dest_obs.as_ref());
        }
        Kind::Symlink => {
            engine.handle_symlink(rel, &dest_path, dest_obs.as_ref());
        }
        Kind::Directory => {
            engine.fail(rel, "source entry is a directory");
        }
        Kind::Special => {
            engine.fail(rel, "special file entries are not supported by this build");
        }
    }
    engine.outcome()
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
    let parent = source.parent().unwrap_or(Path::new("."));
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
    let mut merged = Outcome {
        stats: Stats::default(),
        error: None,
    };
    for (index, source) in sources.iter().enumerate() {
        let meta = fs::symlink_metadata(source);
        let is_dir = meta
            .as_ref()
            .map(|meta| meta.is_dir() && !meta.file_type().is_symlink())
            .unwrap_or(false);
        let outcome = if is_dir {
            sync(
                source,
                dest,
                contents.get(index).copied().unwrap_or(false),
                options.clone(),
            )
        } else {
            let dest_name = single_file_dest_name(dest, sources.len() == 1);
            let (dest_dir, dest_name) = match &dest_name {
                Some(name) => (
                    dest.parent().unwrap_or(Path::new(".")),
                    Some(name.as_os_str()),
                ),
                None => (dest, None),
            };
            sync_file(source, dest_dir, dest_name, options.clone())
        };
        add_stats(&mut merged.stats, &outcome.stats);
        if let Some(error) = outcome.error {
            merged.error = Some(error);
            break;
        }
    }
    merged
}

fn single_file_dest_name(dest: &Path, sole_source: bool) -> Option<OsString> {
    if !sole_source {
        return None;
    }
    match fs::symlink_metadata(dest) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => None,
        _ => dest.file_name().map(|name| name.to_os_string()),
    }
}

fn add_stats(into: &mut Stats, other: &Stats) {
    into.files_scanned = into.files_scanned.saturating_add(other.files_scanned);
    into.files_created = into.files_created.saturating_add(other.files_created);
    into.files_updated = into.files_updated.saturating_add(other.files_updated);
    into.files_skipped = into.files_skipped.saturating_add(other.files_skipped);
    into.entries_deleted = into.entries_deleted.saturating_add(other.entries_deleted);
    into.backups = into.backups.saturating_add(other.backups);
    into.sources_removed = into.sources_removed.saturating_add(other.sources_removed);
    into.dirs_created = into.dirs_created.saturating_add(other.dirs_created);
    into.bytes_transferred = into
        .bytes_transferred
        .saturating_add(other.bytes_transferred);
}

struct Engine<'a> {
    access: &'a mut dyn SourceAccess,
    options: Options,
    stats: Stats,
    error: Option<SyncError>,
    stage_counter: AtomicU64,
    hardlinks: HashMap<[u8; 32], PathBuf>,
    dest_root: PathBuf,
}

impl<'a> Engine<'a> {
    fn new_placeholder() -> Self {
        // Only used to report operand errors before an access exists;
        // replaced immediately by a real access in `sync`.
        struct NoAccess;
        impl SourceAccess for NoAccess {
            fn list_dir(&mut self, rel: &Path) -> Result<Vec<Observed>, SyncError> {
                Err(SyncError::at(rel, "no source access"))
            }
            fn open_file(
                &mut self,
                rel: &Path,
                _observed: &Observed,
            ) -> Result<Box<dyn SourceInput>, SyncError> {
                Err(SyncError::at(rel, "no source access"))
            }
            fn read_link(&mut self, rel: &Path) -> Result<PathBuf, SyncError> {
                Err(SyncError::at(rel, "no source access"))
            }
        }
        // Leak a single NoAccess for the placeholder lifetime; the
        // engine is dropped before any real work happens.
        let access: &'static mut NoAccess = Box::leak(Box::new(NoAccess));
        Engine {
            access,
            options: Options::default(),
            stats: Stats::default(),
            error: None,
            stage_counter: AtomicU64::new(0),
            hardlinks: HashMap::new(),
            dest_root: PathBuf::new(),
        }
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
                self.stats.dirs_created = self.stats.dirs_created.saturating_add(1);
                true
            }
            Err(error) => self.fail_io(dest_root, "cannot inspect destination root", &error),
        }
    }
    fn excluded(&self, rel: &Path, is_dir: bool) -> bool {
        for rule in &self.options.rules {
            if pattern_matches(&rule.pattern, rel, is_dir) {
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
        _dest_obs: Option<&Observed>,
    ) -> bool {
        if !self.check_cancelled(rel) {
            return false;
        }
        let source_entries = match self.access.list_dir(rel) {
            Ok(entries) => entries,
            Err(error) => return self.fail_error(error),
        };
        let dest_entries = match list_local(dest_dir, rel) {
            Ok(entries) => entries,
            Err(error) => return self.fail_error(error),
        };
        let mut dest_only: Vec<Observed> = Vec::new();
        let mut source_index = 0usize;
        let mut dest_index = 0usize;
        while source_index < source_entries.len() || dest_index < dest_entries.len() {
            if self.error.is_some() || !self.check_cancelled(rel) {
                break;
            }
            let source_entry = source_entries.get(source_index);
            let dest_entry = dest_entries.get(dest_index);
            let take_source = match (source_entry, dest_entry) {
                (Some(source), Some(dest)) => source.name.as_bytes() <= dest.name.as_bytes(),
                (Some(_), None) => true,
                _ => false,
            };
            let take_dest = match (source_entry, dest_entry) {
                (Some(source), Some(dest)) => dest.name.as_bytes() <= source.name.as_bytes(),
                (None, Some(_)) => true,
                _ => false,
            };
            if take_source {
                source_index += 1;
            }
            if take_dest {
                dest_index += 1;
            }
            let Some(source) = source_entry.filter(|_| take_source) else {
                if let Some(dest) = dest_entry {
                    dest_only.push(dest.clone());
                }
                continue;
            };
            let dest = dest_entry.filter(|_| take_dest);
            let child_rel = rel.join(&source.name);
            if self.excluded(&child_rel, source.kind == Kind::Directory) {
                continue;
            }
            let dest_path = dest_dir.join(&source.name);
            let handled = match source.kind {
                Kind::Directory => self.handle_directory(&child_rel, &dest_path, source, dest),
                Kind::File => self.handle_file(&child_rel, &dest_path, source, dest),
                Kind::Symlink => self.handle_symlink(&child_rel, &dest_path, dest),
                Kind::Special => self.fail(
                    &child_rel,
                    "special file entries are not supported by this build",
                ),
            };
            if !handled {
                break;
            }
        }
        if self.error.is_some() {
            return false;
        }
        if self.options.delete {
            for entry in &dest_only {
                let child_rel = rel.join(&entry.name);
                let dest_path = dest_dir.join(&entry.name);
                if !self.delete_entry(&child_rel, &dest_path, entry) {
                    break;
                }
            }
        }
        if self.error.is_some() {
            return false;
        }
        self.finalize_directory(dest_dir, rel, source_obs)
    }

    fn handle_directory(
        &mut self,
        rel: &Path,
        dest_path: &Path,
        source: &Observed,
        dest: Option<&Observed>,
    ) -> bool {
        match dest {
            Some(meta) if meta.kind == Kind::Directory => {}
            Some(_) => {
                return self.fail(
                    rel,
                    "source directory would replace a non-directory destination entry",
                );
            }
            None => {
                self.stats.dirs_created = self.stats.dirs_created.saturating_add(1);
                if !self.options.dry_run {
                    let mut builder = fs::DirBuilder::new();
                    if self.options.preserve_permissions {
                        builder.mode(source.mode);
                    }
                    if let Err(error) = builder.create(dest_path) {
                        return self.fail_io(rel, "cannot create destination directory", &error);
                    }
                }
            }
        }
        self.process_directory(rel, dest_path, Some(source), dest)
    }

    fn handle_file(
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
        let existed = dest.is_some();
        if let Some(meta) = dest {
            if meta.kind != Kind::File {
                return self.fail(
                    rel,
                    "destination entry is not a regular file; refusing to replace it",
                );
            }
            if self.options.update_only && meta.modified() > source.modified() {
                self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
                return true;
            }
            let mode_differs = self.options.preserve_permissions && meta.mode != source.mode;
            let times_match = self.options.size_only
                || self.options.ignore_times
                || times_within(source, meta, self.options.modify_window_seconds);
            if !mode_differs && meta.size == source.size && times_match {
                self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
                self.note_hardlink(source, dest_path);
                return true;
            }
        }
        if self.options.dry_run {
            if existed {
                self.stats.files_updated = self.stats.files_updated.saturating_add(1);
            } else {
                self.stats.files_created = self.stats.files_created.saturating_add(1);
            }
            self.note_hardlink(source, dest_path);
            return true;
        }
        if self.options.preserve_hardlinks && source.nlink > 1 {
            if let Some(identity) = source.identity {
                if let Some(first) = self.hardlinks.get(&identity).cloned() {
                    return match self.link_from(&first, dest_path, rel) {
                        Ok(()) => {
                            if existed {
                                self.stats.files_updated =
                                    self.stats.files_updated.saturating_add(1);
                            } else {
                                self.stats.files_created =
                                    self.stats.files_created.saturating_add(1);
                            }
                            if self.options.remove_source_files {
                                match self.access.remove_source_file(rel) {
                                    Ok(()) => {
                                        self.stats.sources_removed =
                                            self.stats.sources_removed.saturating_add(1);
                                    }
                                    Err(error) => return self.fail_error(error),
                                }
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
            }
        }
        match self.copy_atomic(rel, dest_path, source) {
            Ok(bytes) => {
                if existed {
                    self.stats.files_updated = self.stats.files_updated.saturating_add(1);
                } else {
                    self.stats.files_created = self.stats.files_created.saturating_add(1);
                }
                self.stats.bytes_transferred = self.stats.bytes_transferred.saturating_add(bytes);
                self.note_hardlink(source, dest_path);
                if self.options.remove_source_files {
                    match self.access.remove_source_file(rel) {
                        Ok(()) => {
                            self.stats.sources_removed =
                                self.stats.sources_removed.saturating_add(1);
                        }
                        Err(error) => return self.fail_error(error),
                    }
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

    fn backup_target(&self, rel: &Path, dest_path: &Path) -> PathBuf {
        if let Some(dir) = &self.options.backup_dir {
            let root = if dir.is_absolute() {
                dir.clone()
            } else {
                self.dest_root.join(dir)
            };
            root.join(rel)
        } else {
            let mut target = dest_path.as_os_str().to_os_string();
            target.push(&self.options.backup_suffix);
            PathBuf::from(target)
        }
    }

    fn move_to_backup(&mut self, rel: &Path, dest_path: &Path) -> Result<(), SyncError> {
        let target = self.backup_target(rel, dest_path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                SyncError::at(rel, format!("cannot create backup directory: {error}"))
            })?;
        }
        fs::rename(dest_path, &target).map_err(|error| {
            SyncError::at(
                rel,
                format!("cannot move destination entry to backup: {error}"),
            )
        })?;
        self.stats.backups = self.stats.backups.saturating_add(1);
        Ok(())
    }

    fn note_hardlink(&mut self, source: &Observed, dest_path: &Path) {
        if !self.options.preserve_hardlinks || source.nlink <= 1 {
            return;
        }
        if let Some(identity) = source.identity {
            self.hardlinks
                .entry(identity)
                .or_insert_with(|| dest_path.to_path_buf());
        }
    }

    fn link_from(&mut self, first: &Path, dest_path: &Path, rel: &Path) -> Result<(), SyncError> {
        let dest_dir = dest_path.parent().unwrap_or(Path::new("."));
        let pid = std::process::id();
        let stage_path = loop {
            let counter = self.stage_counter.fetch_add(1, Ordering::Relaxed);
            let candidate = dest_dir.join(format!(".sy-stage-linkfile-{pid}-{counter}"));
            match fs::hard_link(first, &candidate) {
                Ok(()) => break candidate,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(SyncError::at(
                        rel,
                        format!("cannot create staging hardlink: {error}"),
                    ));
                }
            }
        };
        if self.options.backup {
            if let Ok(meta) = fs::symlink_metadata(dest_path) {
                if meta.is_file() {
                    self.move_to_backup(rel, dest_path)?;
                }
            }
        }
        fs::rename(&stage_path, dest_path).map_err(|error| {
            let _ = fs::remove_file(&stage_path);
            SyncError::at(rel, format!("cannot publish staged hardlink: {error}"))
        })
    }

    fn copy_atomic(
        &mut self,
        rel: &Path,
        dest_path: &Path,
        source: &Observed,
    ) -> Result<u64, SyncError> {
        let dest_dir = dest_path.parent().unwrap_or(Path::new("."));
        let pid = std::process::id();
        let (mut stage, stage_path) = loop {
            let counter = self.stage_counter.fetch_add(1, Ordering::Relaxed);
            let candidate = dest_dir.join(format!(".sy-stage-{pid}-{counter}"));
            match OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&candidate)
            {
                Ok(file) => break (file, candidate),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(SyncError::at(
                        rel,
                        format!("cannot create staging file: {error}"),
                    ));
                }
            }
        };
        let delta_result = if self.options.delta && source.size >= DELTA_MIN_BYTES {
            self.access.try_delta(rel, source, dest_path, &mut stage)
        } else {
            None
        };
        let result = match delta_result {
            Some(result) => result,
            None => {
                let mut input = self.access.open_file(rel, source)?;
                (|| -> Result<u64, SyncError> {
                    let mut buffer = vec![0u8; 64 * 1024];
                    let mut total: u64 = 0;
                    loop {
                        let read = input.read_chunk(&mut buffer)?;
                        if read == 0 {
                            break;
                        }
                        stage.write_all(&buffer[..read]).map_err(|error| {
                            SyncError::at(rel, format!("cannot write staging file: {error}"))
                        })?;
                        total = total.saturating_add(read as u64);
                        if total > source.size {
                            return Err(SyncError::at(rel, "source file grew during read"));
                        }
                    }
                    stage.flush().map_err(|error| {
                        SyncError::at(rel, format!("cannot flush staging file: {error}"))
                    })?;
                    if total != source.size {
                        return Err(SyncError::at(rel, "source file changed during read"));
                    }
                    input.finish(source)?;
                    Ok(total)
                })()
            }
        };
        match result {
            Ok(bytes) => {
                if self.options.preserve_permissions {
                    let _ = stage.set_permissions(fs::Permissions::from_mode(source.mode));
                }
                if self.options.preserve_times {
                    let _ = futimens_fd(stage.as_raw_fd(), source.modified());
                }
                if self.options.preserve_xattrs || self.options.preserve_acls {
                    for (name, value) in &source.xattrs {
                        let _ = xattr::set(&stage_path, name, value);
                    }
                }
                drop(stage);
                if self.options.backup {
                    if let Ok(meta) = fs::symlink_metadata(dest_path) {
                        if meta.is_file() {
                            self.move_to_backup(rel, dest_path)?;
                        }
                    }
                }
                fs::rename(&stage_path, dest_path).map_err(|error| {
                    SyncError::at(rel, format!("cannot publish staged file: {error}"))
                })?;
                Ok(bytes)
            }
            Err(error) => {
                drop(stage);
                let _ = fs::remove_file(&stage_path);
                Err(error)
            }
        }
    }

    fn handle_symlink(&mut self, rel: &Path, dest_path: &Path, dest: Option<&Observed>) -> bool {
        self.stats.files_scanned = self.stats.files_scanned.saturating_add(1);
        if self.options.existing_only && dest.is_none() {
            self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
            return true;
        }
        if self.options.ignore_existing && dest.is_some() {
            self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
            return true;
        }
        let target = match self.access.read_link(rel) {
            Ok(target) => target,
            Err(error) => return self.fail_error(error),
        };
        if let Some(meta) = dest {
            if meta.kind == Kind::Symlink {
                if fs::read_link(dest_path).ok().as_deref() == Some(target.as_path()) {
                    self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
                    return true;
                }
            } else if meta.kind == Kind::Directory {
                return self.fail(rel, "source symlink would replace a destination directory");
            }
        }
        let existed = dest.is_some();
        if self.options.dry_run {
            if existed {
                self.stats.files_updated = self.stats.files_updated.saturating_add(1);
            } else {
                self.stats.files_created = self.stats.files_created.saturating_add(1);
            }
            return true;
        }
        let dest_dir = dest_path.parent().unwrap_or(Path::new("."));
        let pid = std::process::id();
        let stage_path = loop {
            let counter = self.stage_counter.fetch_add(1, Ordering::Relaxed);
            let candidate = dest_dir.join(format!(".sy-stage-link-{pid}-{counter}"));
            match std::os::unix::fs::symlink(&target, &candidate) {
                Ok(()) => break candidate,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return self.fail_io(rel, "cannot create staging symlink", &error),
            }
        };
        if let Err(error) = fs::rename(&stage_path, dest_path) {
            let _ = fs::remove_file(&stage_path);
            return self.fail_io(rel, "cannot publish staged symlink", &error);
        }
        if existed {
            self.stats.files_updated = self.stats.files_updated.saturating_add(1);
        } else {
            self.stats.files_created = self.stats.files_created.saturating_add(1);
        }
        if self.options.remove_source_files {
            match self.access.remove_source_file(rel) {
                Ok(()) => {
                    self.stats.sources_removed = self.stats.sources_removed.saturating_add(1);
                }
                Err(error) => return self.fail_error(error),
            }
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

    fn record_deletion(&mut self, rel: &Path) -> bool {
        if let Some(max) = self.options.max_delete {
            if self.stats.entries_deleted >= max {
                return self.fail(rel, "maximum number of deletions exceeded");
            }
        }
        self.stats.entries_deleted = self.stats.entries_deleted.saturating_add(1);
        true
    }

    fn delete_entry(&mut self, rel: &Path, path: &Path, entry: &Observed) -> bool {
        if self.excluded(rel, entry.kind == Kind::Directory) && !self.options.delete_excluded {
            return true;
        }
        match entry.kind {
            Kind::Directory => {
                let children = match list_local(path, rel) {
                    Ok(children) => children,
                    Err(error) => return self.fail_error(error),
                };
                let mut all_removed = true;
                for child in &children {
                    let child_rel = rel.join(&child.name);
                    let before = self.stats.entries_deleted;
                    if !self.delete_entry(&child_rel, &path.join(&child.name), child) {
                        return false;
                    }
                    if self.stats.entries_deleted == before {
                        all_removed = false;
                    }
                }
                if all_removed {
                    if !self.options.dry_run {
                        if let Err(error) = fs::remove_dir(path) {
                            return self.fail_io(
                                rel,
                                "cannot remove destination directory",
                                &error,
                            );
                        }
                    }
                    if !self.record_deletion(rel) {
                        return false;
                    }
                }
                true
            }
            _ => {
                if !self.options.dry_run {
                    if self.options.backup {
                        if let Err(error) = self.move_to_backup(rel, path) {
                            return self.fail_error(error);
                        }
                    } else if let Err(error) = fs::remove_file(path) {
                        return self.fail_io(rel, "cannot remove destination entry", &error);
                    }
                }
                self.record_deletion(rel)
            }
        }
    }

    fn count_deletable(
        &mut self,
        rel: &Path,
        dest_dir: &Path,
        source_present: bool,
    ) -> Result<(u64, bool), SyncError> {
        let source_names: HashSet<OsString> = if source_present {
            self.access
                .list_dir(rel)?
                .iter()
                .map(|entry| entry.name.clone())
                .collect()
        } else {
            HashSet::new()
        };
        let dest_entries = list_local(dest_dir, rel)?;
        let mut total: u64 = 0;
        let mut all = true;
        for dest in &dest_entries {
            let child_rel = rel.join(&dest.name);
            if self.excluded(&child_rel, dest.kind == Kind::Directory)
                && !self.options.delete_excluded
            {
                all = false;
                continue;
            }
            if dest.kind == Kind::Directory {
                let matched = source_names.contains(&dest.name);
                let (count, full) =
                    self.count_deletable(&child_rel, &dest_dir.join(&dest.name), matched)?;
                total = total.saturating_add(count);
                if matched {
                    if !full {
                        all = false;
                    }
                } else if full {
                    total = total.saturating_add(1);
                } else {
                    all = false;
                }
            } else if !source_names.contains(&dest.name) {
                total = total.saturating_add(1);
            }
        }
        Ok((total, all))
    }

    fn finalize_directory(
        &mut self,
        dest_dir: &Path,
        rel: &Path,
        source_obs: Option<&Observed>,
    ) -> bool {
        if self.options.dry_run {
            return true;
        }
        let Some(source) = source_obs else {
            return true;
        };
        let dest_meta = match fs::symlink_metadata(dest_dir) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
            Err(error) => return self.fail_io(rel, "cannot inspect destination directory", &error),
        };
        if dest_meta.file_type().is_symlink() || !dest_meta.is_dir() {
            return self.fail(rel, "destination directory changed type during sync");
        }
        if self.options.preserve_permissions {
            if let Err(error) =
                fs::set_permissions(dest_dir, fs::Permissions::from_mode(source.mode))
            {
                return self.fail_io(rel, "cannot apply directory permissions", &error);
            }
        }
        if self.options.preserve_xattrs || self.options.preserve_acls {
            for (name, value) in &source.xattrs {
                let _ = xattr::set(dest_dir, name, value);
            }
        }
        if self.options.preserve_times {
            if let Err(error) = utimensat(dest_dir, source.modified()) {
                return self.fail_io(rel, "cannot apply directory timestamp", &error);
            }
        }
        true
    }
}

fn times_within(source: &Observed, dest: &Observed, window_seconds: u64) -> bool {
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
        tv_sec: seconds as libc::time_t,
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

fn utimensat(path: &Path, time: SystemTime) -> io::Result<()> {
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let times = [omit_timespec(), system_time_timespec(time)];
    if unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) type DeltaSignature = HashMap<u32, Vec<(u64, u64)>>;

pub(crate) enum DeltaOp {
    Copy { offset: u64, len: u64 },
    Data { start: usize, len: usize },
}

fn weak_of(window: &[u8]) -> u32 {
    // Same polynomial as the byte-wise form (257-byte rolling,
    // wrapping u32), evaluated four bytes per multiply so the
    // dependency chain is four times shorter.
    const BASE4: u32 = 257u32.wrapping_pow(4);
    let mut hash: u32 = 0;
    let mut chunks = window.chunks_exact(4);
    for chunk in &mut chunks {
        let combined = (chunk[0] as u32)
            .wrapping_mul(257u32.wrapping_pow(3))
            .wrapping_add((chunk[1] as u32).wrapping_mul(257 * 257))
            .wrapping_add((chunk[2] as u32).wrapping_mul(257))
            .wrapping_add(chunk[3] as u32);
        hash = hash.wrapping_mul(BASE4).wrapping_add(combined);
    }
    for &byte in chunks.remainder() {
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

/// Fast 64-bit block hash for the local delta path. Collisions
/// are possible in principle, so the local writer verifies the
/// staged result byte-for-byte and rewrites on mismatch.
pub(crate) fn strong_fast(window: &[u8]) -> u64 {
    // Four independent FNV-style lanes over 32-byte groups keep
    // four multiply chains in flight; lanes combine at the end.
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut lanes: [u64; 4] = [
        0xcbf2_9ce4_8422_2325,
        0x8422_2325_cbf2_9ce4,
        0x9ce4_8422_2325_cbf2,
        0x2325_cbf2_9ce4_8422,
    ];
    let mut chunks = window.chunks_exact(32);
    for group in &mut chunks {
        for (lane, slot) in lanes.iter_mut().zip(group.chunks_exact(8)) {
            *lane ^= u64::from_le_bytes(slot.try_into().expect("8 bytes"));
            *lane = lane.wrapping_mul(PRIME);
        }
    }
    let mut hash =
        lanes[0] ^ lanes[1].rotate_left(17) ^ lanes[2].rotate_left(34) ^ lanes[3].rotate_left(51);
    for chunk in chunks.remainder().chunks(8) {
        let mut bytes = [0u8; 8];
        bytes[..chunk.len()].copy_from_slice(chunk);
        hash ^= u64::from_le_bytes(bytes);
        hash = hash.wrapping_mul(PRIME);
    }
    hash ^= window.len() as u64;
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(0xff51_afd7_ed55_8ccd);
    hash ^= hash >> 33;
    hash
}

/// Cryptographic block hash (truncated BLAKE3) for wire delta,
/// where no byte-for-byte retry is available.
pub(crate) fn strong_crypto(window: &[u8]) -> u64 {
    let digest = blake3::hash(window);
    u64::from_le_bytes(digest.as_bytes()[..8].try_into().expect("8 bytes"))
}

pub(crate) fn build_signature_map(
    dest: &mut File,
    block: usize,
    rel: &Path,
    crypto: bool,
) -> Result<DeltaSignature, SyncError> {
    let mut signature: DeltaSignature = HashMap::new();
    dest.seek(SeekFrom::Start(0))
        .map_err(|error| SyncError::at(rel, format!("delta seek failed: {error}")))?;
    let mut buffer = vec![0u8; block];
    let mut offset: u64 = 0;
    loop {
        let mut filled = 0usize;
        while filled < block {
            match dest.read(&mut buffer[filled..]) {
                Ok(0) => break,
                Ok(count) => filled += count,
                Err(error) => {
                    return Err(SyncError::at(rel, format!("delta read failed: {error}")));
                }
            }
        }
        if filled < block {
            break;
        }
        let weak = weak_of(&buffer);
        let strong = if crypto {
            strong_crypto(&buffer)
        } else {
            strong_fast(&buffer)
        };
        signature.entry(weak).or_default().push((offset, strong));
        offset += block as u64;
    }
    Ok(signature)
}

pub(crate) fn scan_delta_ops(
    source: &[u8],
    block: usize,
    signature: &DeltaSignature,
    crypto: bool,
) -> Vec<DeltaOp> {
    let mut ops: Vec<DeltaOp> = Vec::new();
    let mut literal_start = 0usize;
    let mut index = 0usize;
    // Bitset prefilter over signature weaks: slide positions
    // almost never match, and a bit test is far cheaper than a
    // hash-map probe per byte.
    const PREFILTER_BITS: usize = 1 << 20;
    let mut prefilter = vec![0u64; PREFILTER_BITS / 64];
    for weak in signature.keys() {
        let slot = (*weak).wrapping_mul(0x9E37_79B1) as usize & (PREFILTER_BITS - 1);
        prefilter[slot / 64] |= 1u64 << (slot % 64);
    }
    if source.len() >= block {
        let mut factor: u32 = 1;
        for _ in 1..block {
            factor = factor.wrapping_mul(257);
        }
        let mut weak = weak_of(&source[..block]);
        while index + block <= source.len() {
            let slot = weak.wrapping_mul(0x9E37_79B1) as usize & (PREFILTER_BITS - 1);
            if prefilter[slot / 64] & (1u64 << (slot % 64)) == 0 {
                if index + block >= source.len() {
                    break;
                }
                weak = weak
                    .wrapping_sub((source[index] as u32).wrapping_mul(factor))
                    .wrapping_mul(257)
                    .wrapping_add(source[index + block] as u32);
                index += 1;
                continue;
            }
            let matched = signature.get(&weak).and_then(|candidates| {
                let window = &source[index..index + block];
                let strong = if crypto {
                    strong_crypto(window)
                } else {
                    strong_fast(window)
                };
                candidates
                    .iter()
                    .find(|(_, candidate)| *candidate == strong)
                    .map(|(candidate_offset, _)| *candidate_offset)
            });
            if let Some(candidate_offset) = matched {
                if literal_start < index {
                    ops.push(DeltaOp::Data {
                        start: literal_start,
                        len: index - literal_start,
                    });
                }
                ops.push(DeltaOp::Copy {
                    offset: candidate_offset,
                    len: block as u64,
                });
                index += block;
                literal_start = index;
                if index + block <= source.len() {
                    weak = weak_of(&source[index..index + block]);
                }
            } else {
                if index + block >= source.len() {
                    break;
                }
                weak = weak
                    .wrapping_sub((source[index] as u32).wrapping_mul(factor))
                    .wrapping_mul(257)
                    .wrapping_add(source[index + block] as u32);
                index += 1;
            }
        }
    }
    if literal_start < source.len() {
        ops.push(DeltaOp::Data {
            start: literal_start,
            len: source.len() - literal_start,
        });
    }
    ops
}

fn delta_write(
    dest: &mut File,
    dest_len: u64,
    source: &[u8],
    stage: &mut File,
    rel: &Path,
) -> Result<u64, SyncError> {
    let block = delta_block_size(dest_len);
    let signature = build_signature_map(dest, block, rel, false)?;
    let ops = scan_delta_ops(source, block, &signature, false);
    let mut total: u64 = 0;
    let mut source_pos = 0usize;
    let mut verified = true;
    for op in ops {
        match op {
            DeltaOp::Copy { offset, len } => {
                dest.seek(SeekFrom::Start(offset))
                    .map_err(|error| SyncError::at(rel, format!("delta seek failed: {error}")))?;
                let expected = &source[source_pos..source_pos + len as usize];
                let mut remaining = len;
                let mut expected_offset = 0usize;
                let mut buffer = vec![0u8; 64 * 1024];
                while remaining > 0 {
                    let want = remaining.min(buffer.len() as u64) as usize;
                    let read = (&mut *dest).read(&mut buffer[..want]).map_err(|error| {
                        SyncError::at(rel, format!("delta write failed: {error}"))
                    })?;
                    if read == 0 {
                        return Err(SyncError::at(rel, "delta copy range changed size"));
                    }
                    if buffer[..read] != expected[expected_offset..expected_offset + read] {
                        verified = false;
                    }
                    stage.write_all(&buffer[..read]).map_err(|error| {
                        SyncError::at(rel, format!("delta write failed: {error}"))
                    })?;
                    remaining -= read as u64;
                    expected_offset += read;
                }
                source_pos += len as usize;
                total = total.saturating_add(len);
            }
            DeltaOp::Data { start, len } => {
                debug_assert_eq!(start, source_pos);
                stage
                    .write_all(&source[start..start + len])
                    .map_err(|error| SyncError::at(rel, format!("delta write failed: {error}")))?;
                source_pos += len;
                total = total.saturating_add(len as u64);
            }
        }
    }
    // The fast block hash can collide; copied blocks were
    // compared against the source as they streamed through, and
    // any mismatch falls back to a whole-file write.
    if verified && source_pos == source.len() {
        return Ok(total);
    }
    stage
        .set_len(0)
        .and_then(|()| stage.seek(SeekFrom::Start(0)))
        .map_err(|error| SyncError::at(rel, format!("delta rewrite failed: {error}")))?;
    stage
        .write_all(source)
        .map_err(|error| SyncError::at(rel, format!("delta rewrite failed: {error}")))?;
    Ok(source.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
