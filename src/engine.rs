//! Clean-slate destination-driven sync core.
//!
//! One directory at a time: list both sides, merge by name, publish
//! ready files immediately (staged rename in the destination
//! directory), and apply directory metadata postorder. A late error
//! stops admission but keeps already-published independent work.
//! See `docs/clean-slate.md` for the milestone plan.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct Options {
    pub dry_run: bool,
    pub preserve_times: bool,
    pub preserve_permissions: bool,
    pub verbose: bool,
    pub ignore_existing: bool,
    pub existing_only: bool,
    pub update_only: bool,
    pub size_only: bool,
    pub ignore_times: bool,
    pub modify_window_seconds: u64,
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
            verbose: false,
            ignore_existing: false,
            existing_only: false,
            update_only: false,
            size_only: false,
            ignore_times: false,
            modify_window_seconds: 0,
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
    pub dirs_created: u64,
    pub bytes_transferred: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncError {
    pub path: PathBuf,
    pub message: String,
}

impl SyncError {
    fn at(path: &Path, message: impl Into<String>) -> Self {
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

struct Engine {
    options: Options,
    stats: Stats,
    error: Option<SyncError>,
    stage_counter: AtomicU64,
}

impl Engine {
    fn fail(&mut self, path: &Path, message: impl Into<String>) -> bool {
        if self.error.is_none() {
            self.error = Some(SyncError::at(path, message));
        }
        false
    }
    fn fail_io(&mut self, path: &Path, context: &str, error: &io::Error) -> bool {
        self.fail(path, format!("{context}: {error}"))
    }
    fn check_cancelled(&mut self, path: &Path) -> bool {
        if self.options.cancelled.load(Ordering::Acquire) {
            self.fail(path, "cancelled")
        } else {
            true
        }
    }
}

/// Synchronize `source` onto `destination`.
///
/// With `contents`, the children of `source` land in `destination`
/// (rsync trailing-slash semantics); otherwise `destination` gains a
/// child named after `source`'s final component.
pub fn sync(source: &Path, destination: &Path, contents: bool, options: Options) -> Outcome {
    let mut engine = Engine {
        options,
        stats: Stats::default(),
        error: None,
        stage_counter: AtomicU64::new(0),
    };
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
    match fs::symlink_metadata(&root_destination) {
        Ok(meta) if meta.file_type().is_symlink() => {
            engine.fail(
                destination,
                "destination root is a symlink; refusing to follow it",
            );
            return engine.outcome();
        }
        Ok(meta) if !meta.is_dir() => {
            engine.fail(
                destination,
                "destination root exists and is not a directory",
            );
            return engine.outcome();
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !engine.options.dry_run {
                if let Err(error) = fs::create_dir_all(&root_destination) {
                    engine.fail_io(destination, "cannot create destination root", &error);
                    return engine.outcome();
                }
            }
            engine.stats.dirs_created = engine.stats.dirs_created.saturating_add(1);
        }
        Err(error) => {
            engine.fail_io(destination, "cannot inspect destination root", &error);
            return engine.outcome();
        }
    }
    engine.process_directory(source, &root_destination, Path::new(""));
    engine.outcome()
}

impl Engine {
    fn outcome(self) -> Outcome {
        Outcome {
            stats: self.stats,
            error: self.error,
        }
    }

    fn process_directory(&mut self, source_dir: &Path, dest_dir: &Path, rel: &Path) -> bool {
        if !self.check_cancelled(rel) {
            return false;
        }
        let source_names = match list_sorted(source_dir) {
            Ok(names) => names,
            Err(error) => return self.fail_io(rel, "cannot list source directory", &error),
        };
        let dest_names = match list_sorted(dest_dir) {
            Ok(names) => names,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return self.fail_io(rel, "cannot list destination directory", &error),
        };
        let mut source_index = 0usize;
        let mut dest_index = 0usize;
        while source_index < source_names.len() || dest_index < dest_names.len() {
            if self.error.is_some() || !self.check_cancelled(rel) {
                break;
            }
            let source_name = source_names.get(source_index);
            let dest_name = dest_names.get(dest_index);
            let take_source = match (source_name, dest_name) {
                (Some(source), Some(dest)) => {
                    source.as_os_str().as_bytes() <= dest.as_os_str().as_bytes()
                }
                (Some(_), None) => true,
                _ => false,
            };
            let take_dest = match (source_name, dest_name) {
                (Some(source), Some(dest)) => {
                    dest.as_os_str().as_bytes() <= source.as_os_str().as_bytes()
                }
                (None, Some(_)) => true,
                _ => false,
            };
            if take_source {
                source_index += 1;
            }
            if take_dest {
                dest_index += 1;
            }
            let Some(name) = source_name.or(dest_name) else {
                break;
            };
            if !take_source {
                // Destination-only entry: no deletion in this milestone.
                continue;
            }
            let child_rel = rel.join(name);
            let source_path = source_dir.join(name);
            let dest_path = dest_dir.join(name);
            let source_meta = match fs::symlink_metadata(&source_path) {
                Ok(meta) => meta,
                Err(error) => {
                    return self.fail_io(&child_rel, "cannot inspect source entry", &error);
                }
            };
            let dest_meta = match fs::symlink_metadata(&dest_path) {
                Ok(meta) => Some(meta),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => {
                    return self.fail_io(&child_rel, "cannot inspect destination entry", &error);
                }
            };
            let file_type = source_meta.file_type();
            if self.excluded(&child_rel, file_type.is_dir()) {
                continue;
            }
            let handled = if file_type.is_dir() {
                self.handle_directory(
                    &source_path,
                    &dest_path,
                    &child_rel,
                    &source_meta,
                    dest_meta.as_ref(),
                )
            } else if file_type.is_file() {
                self.handle_file(
                    &source_path,
                    &dest_path,
                    &child_rel,
                    &source_meta,
                    dest_meta.as_ref(),
                )
            } else if file_type.is_symlink() {
                self.handle_symlink(&source_path, &dest_path, &child_rel, dest_meta.as_ref())
            } else {
                self.fail(
                    &child_rel,
                    "special file entries are not supported by this build",
                )
            };
            if !handled {
                break;
            }
        }
        if self.error.is_some() {
            return false;
        }
        self.finalize_directory(source_dir, dest_dir, rel)
    }

    fn handle_directory(
        &mut self,
        source_path: &Path,
        dest_path: &Path,
        rel: &Path,
        source_meta: &fs::Metadata,
        dest_meta: Option<&fs::Metadata>,
    ) -> bool {
        match dest_meta {
            Some(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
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
                        builder.mode(source_meta.mode());
                    }
                    if let Err(error) = builder.create(dest_path) {
                        return self.fail_io(rel, "cannot create destination directory", &error);
                    }
                }
            }
        }
        self.process_directory(source_path, dest_path, rel)
    }

    fn handle_file(
        &mut self,
        source_path: &Path,
        dest_path: &Path,
        rel: &Path,
        source_meta: &fs::Metadata,
        dest_meta: Option<&fs::Metadata>,
    ) -> bool {
        self.stats.files_scanned = self.stats.files_scanned.saturating_add(1);
        if self.options.existing_only && dest_meta.is_none() {
            self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
            return true;
        }
        if self.options.ignore_existing && dest_meta.is_some() {
            self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
            return true;
        }
        let existed = dest_meta.is_some();
        if let Some(meta) = dest_meta {
            if !meta.is_file() || meta.file_type().is_symlink() {
                return self.fail(
                    rel,
                    "destination entry is not a regular file; refusing to replace it",
                );
            }
            if self.options.update_only {
                if let (Ok(source_time), Ok(dest_time)) = (source_meta.modified(), meta.modified())
                {
                    if dest_time > source_time {
                        self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
                        return true;
                    }
                }
            }
            let mode_differs =
                self.options.preserve_permissions && meta.mode() != source_meta.mode();
            let times_match = self.options.size_only
                || self.options.ignore_times
                || times_within(source_meta, meta, self.options.modify_window_seconds);
            if !mode_differs && meta.len() == source_meta.len() && times_match {
                self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
                return true;
            }
        }
        if self.options.dry_run {
            if existed {
                self.stats.files_updated = self.stats.files_updated.saturating_add(1);
            } else {
                self.stats.files_created = self.stats.files_created.saturating_add(1);
            }
            return true;
        }
        match self.copy_atomic(source_path, dest_path, rel) {
            Ok(bytes) => {
                if existed {
                    self.stats.files_updated = self.stats.files_updated.saturating_add(1);
                } else {
                    self.stats.files_created = self.stats.files_created.saturating_add(1);
                }
                self.stats.bytes_transferred = self.stats.bytes_transferred.saturating_add(bytes);
                if self.options.verbose {
                    println!(
                        "{} {}",
                        if existed { "update" } else { "create" },
                        rel.display()
                    );
                }
                true
            }
            Err(error) => {
                if self.error.is_none() {
                    self.error = Some(error);
                }
                false
            }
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

    fn handle_symlink(
        &mut self,
        source_path: &Path,
        dest_path: &Path,
        rel: &Path,
        dest_meta: Option<&fs::Metadata>,
    ) -> bool {
        self.stats.files_scanned = self.stats.files_scanned.saturating_add(1);
        if self.options.existing_only && dest_meta.is_none() {
            self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
            return true;
        }
        if self.options.ignore_existing && dest_meta.is_some() {
            self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
            return true;
        }
        let target = match fs::read_link(source_path) {
            Ok(target) => target,
            Err(error) => return self.fail_io(rel, "cannot read symlink target", &error),
        };
        if let Some(meta) = dest_meta {
            if meta.file_type().is_symlink() {
                if fs::read_link(dest_path).ok().as_deref() == Some(target.as_path()) {
                    self.stats.files_skipped = self.stats.files_skipped.saturating_add(1);
                    return true;
                }
            } else if meta.is_dir() {
                return self.fail(rel, "source symlink would replace a destination directory");
            }
        }
        let existed = dest_meta.is_some();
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

    fn copy_atomic(
        &mut self,
        source_path: &Path,
        dest_path: &Path,
        rel: &Path,
    ) -> Result<u64, SyncError> {
        let mut source = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(source_path)
            .map_err(|error| SyncError::at(rel, format!("cannot open source file: {error}")))?;
        let before = source
            .metadata()
            .map_err(|error| SyncError::at(rel, format!("cannot inspect source file: {error}")))?;
        let dest_dir = dest_path.parent().unwrap_or(Path::new("."));
        let pid = std::process::id();
        let (mut stage, stage_path) = loop {
            let counter = self.stage_counter.fetch_add(1, Ordering::Relaxed);
            let candidate = dest_dir.join(format!(".sy-stage-{pid}-{counter}"));
            match OpenOptions::new()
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
        let copy_result = (|| -> io::Result<u64> {
            let mut buffer = vec![0u8; 64 * 1024];
            let mut total: u64 = 0;
            loop {
                let read = source.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                stage.write_all(&buffer[..read])?;
                total = total.saturating_add(read as u64);
            }
            stage.flush()?;
            Ok(total)
        })();
        let bytes = match copy_result {
            Ok(bytes) => bytes,
            Err(error) => {
                let _ = fs::remove_file(&stage_path);
                return Err(SyncError::at(
                    rel,
                    format!("cannot write staging file: {error}"),
                ));
            }
        };
        if self.options.preserve_permissions {
            let _ = stage.set_permissions(fs::Permissions::from_mode(before.mode()));
        }
        if self.options.preserve_times {
            if let Ok(modified) = before.modified() {
                let _ = futimens_fd(stage.as_raw_fd(), modified);
            }
        }
        drop(stage);
        let after = source
            .metadata()
            .map_err(|error| SyncError::at(rel, format!("cannot re-inspect source file: {error}")));
        let changed = match after {
            Ok(after) => {
                after.dev() != before.dev()
                    || after.ino() != before.ino()
                    || after.len() != before.len()
                    || after.modified().ok() != before.modified().ok()
            }
            Err(error) => {
                let _ = fs::remove_file(&stage_path);
                return Err(error);
            }
        };
        if changed {
            let _ = fs::remove_file(&stage_path);
            return Err(SyncError::at(rel, "source file changed during read"));
        }
        fs::rename(&stage_path, dest_path)
            .map_err(|error| SyncError::at(rel, format!("cannot publish staged file: {error}")))?;
        Ok(bytes)
    }

    fn finalize_directory(&mut self, source_dir: &Path, dest_dir: &Path, rel: &Path) -> bool {
        if self.options.dry_run {
            return true;
        }
        let source_meta = match fs::symlink_metadata(source_dir) {
            Ok(meta) => meta,
            Err(error) => return self.fail_io(rel, "cannot inspect source directory", &error),
        };
        let dest_meta = match fs::symlink_metadata(dest_dir) {
            Ok(meta) => meta,
            Err(error) => return self.fail_io(rel, "cannot inspect destination directory", &error),
        };
        if dest_meta.file_type().is_symlink() || !dest_meta.is_dir() {
            return self.fail(rel, "destination directory changed type during sync");
        }
        if self.options.preserve_permissions {
            if let Err(error) =
                fs::set_permissions(dest_dir, fs::Permissions::from_mode(source_meta.mode()))
            {
                return self.fail_io(rel, "cannot apply directory permissions", &error);
            }
        }
        if self.options.preserve_times {
            if let Ok(modified) = source_meta.modified() {
                if let Err(error) = utimensat(dest_dir, modified) {
                    return self.fail_io(rel, "cannot apply directory timestamp", &error);
                }
            }
        }
        true
    }
}

fn list_sorted(dir: &Path) -> io::Result<Vec<OsString>> {
    let mut names: Vec<OsString> = Vec::new();
    for entry in fs::read_dir(dir)? {
        names.push(entry?.file_name());
    }
    names.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    Ok(names)
}

fn system_time_timespec(time: SystemTime) -> libc::timespec {
    let (seconds, nanos): (i128, i128) = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => (duration.as_secs() as i128, duration.subsec_nanos() as i128),
        Err(error) => {
            let duration = error.duration();
            (
                -(duration.as_secs() as i128) - 1,
                1_000_000_000 - duration.subsec_nanos() as i128,
            )
        }
    };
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

fn times_within(source: &fs::Metadata, dest: &fs::Metadata, window_seconds: u64) -> bool {
    let (Ok(source_time), Ok(dest_time)) = (source.modified(), dest.modified()) else {
        return source.modified().ok() == dest.modified().ok();
    };
    let diff = if source_time >= dest_time {
        source_time.duration_since(dest_time).unwrap_or_default()
    } else {
        dest_time.duration_since(source_time).unwrap_or_default()
    };
    diff <= std::time::Duration::from_secs(window_seconds)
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
