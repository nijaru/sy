//! Remote transport for the clean-slate engine.
//!
//! One framed postcard channel over stdio/SSH carries directory
//! listings, file streams, symlink targets, and the final outcome.
//! The destination side always runs the shared engine; this module
//! adapts a remote source into it (PULL) or runs the engine on the
//! agent against a local source served over the same channel (PUSH).

use crate::engine::{
    build_signature, delta_block_size, metadata_identity, open_root_relative_file,
    parent_or_current, parse_ignore_rules, read_root_ignore_bytes, read_root_relative_link,
    remove_root_relative_entry, run_remote, run_single_file, run_single_file_with_obs,
    scan_immediate, stream_delta, write_stage_chunk, zero_chunk, DeltaOp, DeltaSignature,
    FileIdentity, FileRequest, FilterRule, Kind, Listing, Observed, Options, OrderedListing,
    Outcome, SignatureEntry, SourceAccess, SourceInput, SourceStamp, Stats, SyncError, BATCH_BYTES,
    BATCH_FILES, MAX_CHUNK_BYTES,
};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const VERSION: u32 = 9;
const DIRECTORY_PAGE: usize = 1024;
const DIRECTORY_BYTES: usize = 1024 * 1024;
const MAX_FRAME_BYTES: u32 = 64 * 1024 * 1024;
const DIRECTION_PULL: u8 = 0;
const DIRECTION_PUSH: u8 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireOptions {
    dry_run: bool,
    preserve_times: bool,
    preserve_permissions: bool,
    preserve_hardlinks: bool,
    preserve_xattrs: bool,
    preserve_acls: bool,
    delta: bool,
    compress: bool,
    backup: bool,
    backup_dir: Option<Vec<u8>>,
    backup_suffix: String,
    remove_source_files: bool,
    ignore_existing: bool,
    existing_only: bool,
    update_only: bool,
    size_only: bool,
    ignore_times: bool,
    modify_window_seconds: u64,
    delete: bool,
    delete_excluded: bool,
    max_delete: Option<u64>,
    rules: Vec<RuleWire>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RuleWire {
    include: bool,
    pattern: String,
    scope: Vec<u8>,
}

impl From<&Options> for WireOptions {
    fn from(options: &Options) -> Self {
        Self {
            dry_run: options.dry_run,
            preserve_times: options.preserve_times,
            preserve_permissions: options.preserve_permissions,
            preserve_hardlinks: options.preserve_hardlinks,
            preserve_xattrs: options.preserve_xattrs,
            preserve_acls: options.preserve_acls,
            delta: options.delta,
            compress: options.compress,
            backup: options.backup,
            backup_dir: options
                .backup_dir
                .as_ref()
                .map(|path| path.as_os_str().as_bytes().to_vec()),
            backup_suffix: options.backup_suffix.clone(),
            remove_source_files: options.remove_source_files,
            ignore_existing: options.ignore_existing,
            existing_only: options.existing_only,
            update_only: options.update_only,
            size_only: options.size_only,
            ignore_times: options.ignore_times,
            modify_window_seconds: options.modify_window_seconds,
            delete: options.delete,
            delete_excluded: options.delete_excluded,
            max_delete: options.max_delete,
            rules: options
                .rules
                .iter()
                .map(|rule| RuleWire {
                    include: rule.include,
                    pattern: rule.pattern.clone(),
                    scope: rule.scope.as_os_str().as_bytes().to_vec(),
                })
                .collect(),
        }
    }
}

impl From<&WireOptions> for Options {
    fn from(options: &WireOptions) -> Self {
        Self {
            dry_run: options.dry_run,
            preserve_times: options.preserve_times,
            preserve_permissions: options.preserve_permissions,
            preserve_hardlinks: options.preserve_hardlinks,
            preserve_xattrs: options.preserve_xattrs,
            preserve_acls: options.preserve_acls,
            delta: options.delta,
            compress: options.compress,
            backup: options.backup,
            backup_dir: options
                .backup_dir
                .as_ref()
                .map(|bytes| PathBuf::from(std::ffi::OsString::from_vec(bytes.clone()))),
            backup_suffix: options.backup_suffix.clone(),
            remove_source_files: options.remove_source_files,
            verbose: false,
            ignore_existing: options.ignore_existing,
            existing_only: options.existing_only,
            update_only: options.update_only,
            size_only: options.size_only,
            ignore_times: options.ignore_times,
            modify_window_seconds: options.modify_window_seconds,
            delete: options.delete,
            delete_excluded: options.delete_excluded,
            max_delete: options.max_delete,
            rules: options
                .rules
                .iter()
                .map(|rule| FilterRule {
                    include: rule.include,
                    pattern: rule.pattern.clone(),
                    scope: path_from_bytes(&rule.scope),
                })
                .collect(),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EntryWire {
    name: Vec<u8>,
    kind: u8,
    size: u64,
    modified_seconds: i64,
    modified_nanoseconds: u32,
    mode: u32,
    nlink: u64,
    xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    identity: Option<FileIdentity>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StatsWire {
    files_scanned: u64,
    files_created: u64,
    files_updated: u64,
    files_skipped: u64,
    entries_deleted: u64,
    backups: u64,
    sources_removed: u64,
    dirs_created: u64,
    bytes_transferred: u64,
}

impl From<&Stats> for StatsWire {
    fn from(stats: &Stats) -> Self {
        Self {
            files_scanned: stats.files_scanned,
            files_created: stats.files_created,
            files_updated: stats.files_updated,
            files_skipped: stats.files_skipped,
            entries_deleted: stats.entries_deleted,
            backups: stats.backups,
            sources_removed: stats.sources_removed,
            dirs_created: stats.dirs_created,
            bytes_transferred: stats.bytes_transferred,
        }
    }
}

impl From<&StatsWire> for Stats {
    fn from(stats: &StatsWire) -> Self {
        Self {
            files_scanned: stats.files_scanned,
            files_created: stats.files_created,
            files_updated: stats.files_updated,
            files_skipped: stats.files_skipped,
            entries_deleted: stats.entries_deleted,
            backups: stats.backups,
            sources_removed: stats.sources_removed,
            dirs_created: stats.dirs_created,
            bytes_transferred: stats.bytes_transferred,
        }
    }
}

const MAX_DELTA_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ErrorWire {
    path: Vec<u8>,
    message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Message {
    Hello {
        version: u32,
        direction: u8,
        root: Vec<u8>,
        options: WireOptions,
        single_file: Option<Vec<u8>>,
        dest_file_name: Option<Vec<u8>>,
    },
    HelloOk,
    Error {
        message: String,
    },
    ListDir {
        rel: Vec<u8>,
        readahead: bool,
    },
    Directory {
        rel: Vec<u8>,
        listing: Result<Vec<EntryWire>, String>,
    },
    DirectoryEnd,
    WideStart {
        rel: Vec<u8>,
    },
    WideChunk(Vec<EntryWire>),
    WideEnd {
        count: u64,
    },
    ObserveEntry {
        rel: Vec<u8>,
    },
    ReadIgnore {
        rel: Vec<u8>,
    },
    IgnoreFile {
        data: Option<Vec<u8>>,
    },
    Observed {
        entry: EntryWire,
    },
    Listing {
        entries: Vec<EntryWire>,
        error: Option<String>,
    },
    GetFiles(Vec<FileRequest>),
    FileStart {
        identity: FileIdentity,
        size: u64,
        compressed: bool,
    },
    Chunk {
        data: Vec<u8>,
    },
    // Exactly MAX_CHUNK_BYTES logical zeros, including in compressed streams.
    ZeroChunk,
    FileEnd {
        identity: FileIdentity,
        hash: [u8; 32],
    },
    FileError {
        message: String,
    },
    SendSignature {
        rel: Vec<u8>,
        identity: Option<FileIdentity>,
        size: u64,
        block_size: u32,
        entries: Vec<SignatureEntry>,
    },
    DeltaData {
        data: Vec<u8>,
    },
    DeltaCopy {
        offset: u64,
        len: u64,
    },
    DeltaEnd {
        total: u64,
        hash: [u8; 32],
    },
    RemoveSource {
        rel: Vec<u8>,
        expected: SourceStamp,
        digest: [u8; 32],
    },
    RemoveOk,
    ReadLink {
        rel: Vec<u8>,
    },
    LinkTarget {
        target: Vec<u8>,
    },
    Outcome {
        stats: StatsWire,
        error: Option<ErrorWire>,
    },
    Close,
}

struct FrameIo<R: Read, W: Write> {
    reader: R,
    writer: W,
}

impl<R: Read, W: Write> FrameIo<R, W> {
    fn read_message(&mut self) -> io::Result<Message> {
        self.read_sized().map(|(message, _)| message)
    }
    fn read_sized(&mut self) -> io::Result<(Message, usize)> {
        let mut header = [0u8; 4];
        self.reader.read_exact(&mut header)?;
        let len = u32::from_le_bytes(header);
        if len > MAX_FRAME_BYTES {
            return Err(invalid_data("wire frame too large"));
        }
        let mut payload = vec![0u8; len as usize];
        self.reader.read_exact(&mut payload)?;
        let (message, trailing) = postcard::take_from_bytes(&payload)
            .map_err(|error| invalid_data(format!("invalid wire frame: {error}")))?;
        if !trailing.is_empty() {
            return Err(invalid_data("trailing bytes in wire frame"));
        }
        Ok((message, payload.len()))
    }
    fn write_message(&mut self, message: &Message) -> io::Result<()> {
        self.write_sized(message).map(|_| ())
    }
    fn write_sized(&mut self, message: &Message) -> io::Result<usize> {
        let payload = postcard::to_allocvec(message)
            .map_err(|error| invalid_data(format!("cannot encode wire frame: {error}")))?;
        if payload.len() > MAX_FRAME_BYTES as usize {
            return Err(invalid_data("wire frame too large"));
        }
        self.writer
            .write_all(&(payload.len() as u32).to_le_bytes())?;
        self.writer.write_all(&payload)?;
        // Streaming payloads rely on the buffered writer flushing
        // when full and on the terminal frame below flushing; a
        // flush per 64 KiB chunk was measured as pure syscall cost.
        match message {
            Message::Directory { .. }
            | Message::WideStart { .. }
            | Message::WideChunk(_)
            | Message::WideEnd { .. }
            | Message::FileStart { .. }
            | Message::FileEnd { .. }
            | Message::Chunk { .. }
            | Message::ZeroChunk
            | Message::DeltaData { .. }
            | Message::DeltaCopy { .. } => Ok(()),
            _ => self.writer.flush(),
        }?;
        Ok(payload.len())
    }
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn path_bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_bytes().to_vec()
}

fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}

fn validate_wire_name(bytes: &[u8]) -> Result<OsString, String> {
    if bytes.is_empty()
        || bytes == b"."
        || bytes == b".."
        || bytes.contains(&b'/')
        || bytes.contains(&0)
    {
        return Err("invalid single-file name in wire hello".to_string());
    }
    Ok(OsString::from_vec(bytes.to_vec()))
}

struct RemoteAccess<R: Read, W: Write> {
    io: Rc<RefCell<FrameIo<R, W>>>,
    cancelled: Arc<AtomicBool>,
    requested: VecDeque<PathBuf>,
    readahead: bool,
    directories: VecDeque<(PathBuf, Result<Listing, SyncError>)>,
}

impl<R: Read, W: Write> RemoteAccess<R, W> {
    fn new(reader: R, writer: W) -> Self {
        Self {
            io: Rc::new(RefCell::new(FrameIo { reader, writer })),
            cancelled: Arc::new(AtomicBool::new(false)),
            requested: VecDeque::new(),
            readahead: false,
            directories: VecDeque::new(),
        }
    }
    fn send(&self, message: &Message, rel: &Path) -> Result<(), SyncError> {
        if !self.requested.is_empty()
            && !matches!(message, Message::Close | Message::Outcome { .. })
        {
            return Err(SyncError::at(rel, "unconsumed file replies"));
        }
        self.io
            .borrow_mut()
            .write_message(message)
            .map_err(|error| SyncError::at(rel, format!("cannot send wire request: {error}")))
    }
    fn close_pull(&self, mut outcome: Outcome) -> Outcome {
        let root = Path::new("");
        // A failure can leave payload in flight. Never wait for a close
        // reply behind that payload or replace the original error.
        let sent = self.send(&Message::Close, root);
        if outcome.error.is_none() {
            outcome.error = match sent.and_then(|()| self.recv(root)) {
                Ok(Message::Close) if self.requested.is_empty() && self.directories.is_empty() => {
                    None
                }
                Ok(_) => Some(SyncError::at(root, "unexpected end of pull session")),
                Err(error) => Some(error),
            };
        }
        outcome
    }

    fn recv(&self, rel: &Path) -> Result<Message, SyncError> {
        self.io
            .borrow_mut()
            .read_message()
            .map_err(|error| SyncError::at(rel, format!("cannot read wire reply: {error}")))
    }
}

struct RemoteInput<R: Read, W: Write> {
    io: Rc<RefCell<FrameIo<R, W>>>,
    rel: PathBuf,
    start_identity: FileIdentity,
    pending: Vec<u8>,
    position: usize,
    end: Option<(FileIdentity, [u8; 32])>,
    hasher: blake3::Hasher,
    compressed: bool,
}

impl<R: Read, W: Write> SourceInput for RemoteInput<R, W> {
    fn read_chunk(&mut self, buffer: &mut [u8]) -> Result<usize, SyncError> {
        loop {
            if self.position < self.pending.len() {
                let count = (self.pending.len() - self.position).min(buffer.len());
                buffer[..count]
                    .copy_from_slice(&self.pending[self.position..self.position + count]);
                self.position += count;
                return Ok(count);
            }
            if self.end.is_some() {
                return Ok(0);
            }
            let message = self.io.borrow_mut().read_message().map_err(|error| {
                SyncError::at(&self.rel, format!("cannot read file chunk: {error}"))
            })?;
            match message {
                Message::ZeroChunk => {
                    self.pending.clear();
                    self.pending.resize(MAX_CHUNK_BYTES, 0);
                    self.hasher.update(&self.pending);
                    self.position = 0;
                }
                Message::Chunk { data } => {
                    let raw = if self.compressed {
                        let mut decoder =
                            zstd::stream::read::Decoder::new(&data[..]).map_err(|error| {
                                SyncError::at(
                                    &self.rel,
                                    format!("cannot decompress chunk: {error}"),
                                )
                            })?;
                        let mut raw = Vec::new();
                        decoder
                            .by_ref()
                            .take(MAX_CHUNK_BYTES as u64 + 1)
                            .read_to_end(&mut raw)
                            .map_err(|error| {
                                SyncError::at(
                                    &self.rel,
                                    format!("cannot decompress chunk: {error}"),
                                )
                            })?;
                        if raw.len() > MAX_CHUNK_BYTES {
                            return Err(SyncError::at(&self.rel, "compressed chunk exceeds limit"));
                        }
                        raw
                    } else {
                        if data.len() > MAX_CHUNK_BYTES {
                            return Err(SyncError::at(&self.rel, "wire chunk exceeds limit"));
                        }
                        data
                    };
                    self.hasher.update(&raw);
                    self.pending = raw;
                    self.position = 0;
                }
                Message::FileEnd { identity, hash } => {
                    self.end = Some((identity, hash));
                    return Ok(0);
                }
                Message::FileError { message } => {
                    return Err(SyncError::at(&self.rel, message));
                }
                other => {
                    return Err(SyncError::at(
                        &self.rel,
                        format!("unexpected wire message: {other:?}"),
                    ));
                }
            }
        }
    }
    fn finish(&mut self, observed: &Observed) -> Result<(), SyncError> {
        let Some((identity, hash)) = self.end else {
            return Err(SyncError::at(
                &self.rel,
                "source file stream ended without completion",
            ));
        };
        if identity != self.start_identity {
            return Err(SyncError::at(
                &self.rel,
                "source file identity changed during read",
            ));
        }
        if let Some(expected) = observed.identity {
            if expected != identity {
                return Err(SyncError::at(
                    &self.rel,
                    "source file identity changed during read",
                ));
            }
        }
        if hash != *self.hasher.finalize().as_bytes() {
            return Err(SyncError::at(&self.rel, "source file digest mismatch"));
        }
        Ok(())
    }
}

fn observed_from_wire(
    entry: EntryWire,
    rel: &Path,
    require_name: bool,
) -> Result<Observed, SyncError> {
    let kind = match entry.kind {
        0 => Kind::File,
        1 => Kind::Directory,
        2 => Kind::Symlink,
        _ => Kind::Special,
    };
    let raw_name = entry.name;
    if require_name
        && (raw_name.is_empty()
            || raw_name == b"."
            || raw_name == b".."
            || raw_name.contains(&b'/')
            || raw_name.contains(&0))
    {
        return Err(SyncError::at(rel, "invalid name in listing"));
    }
    let name = if require_name {
        OsString::from_vec(raw_name)
    } else {
        OsString::new()
    };
    let mut xattrs = Vec::with_capacity(entry.xattrs.len());
    for (name, value) in entry.xattrs {
        if name.is_empty() || name.contains(&0) {
            return Err(SyncError::at(rel, "invalid extended attribute name"));
        }
        xattrs.push((OsString::from_vec(name), value));
    }
    Ok(Observed {
        name,
        kind,
        size: entry.size,
        modified_seconds: entry.modified_seconds,
        modified_nanoseconds: entry.modified_nanoseconds,
        mode: entry.mode,
        nlink: entry.nlink,
        xattrs,
        identity: entry.identity,
    })
}

fn entry_from_wire(entry: EntryWire, rel: &Path) -> Result<Observed, SyncError> {
    observed_from_wire(entry, rel, true)
}

fn decode_listing(
    rel: &Path,
    listing: Result<Vec<EntryWire>, String>,
) -> Result<Vec<Observed>, SyncError> {
    let entries = listing.map_err(|message| SyncError::at(rel, message))?;
    let mut observed = Vec::with_capacity(entries.len());
    for entry in entries {
        observed.push(entry_from_wire(entry, rel)?);
    }
    if observed.windows(2).any(|pair| pair[0].name >= pair[1].name) {
        return Err(SyncError::at(rel, "unordered or duplicate directory entry"));
    }
    Ok(observed)
}

fn entry_to_wire(observed: &Observed) -> EntryWire {
    let kind = match observed.kind {
        Kind::File => 0,
        Kind::Directory => 1,
        Kind::Symlink => 2,
        Kind::Special => 3,
    };
    EntryWire {
        name: observed.name.as_os_str().as_bytes().to_vec(),
        kind,
        size: observed.size,
        modified_seconds: observed.modified_seconds,
        modified_nanoseconds: observed.modified_nanoseconds,
        mode: observed.mode,
        nlink: observed.nlink,
        xattrs: observed
            .xattrs
            .iter()
            .map(|(name, value)| (name.as_os_str().as_bytes().to_vec(), value.clone()))
            .collect(),
        identity: observed.identity,
    }
}

impl<R: Read + 'static, W: Write + 'static> SourceAccess for RemoteAccess<R, W> {
    fn batches_files(&self) -> bool {
        true
    }

    fn request_files(&mut self, dir: &Path, files: Vec<FileRequest>) -> Result<(), SyncError> {
        let paths = files
            .iter()
            .map(|file| path_from_bytes(&file.rel))
            .collect();
        self.send(&Message::GetFiles(files), dir)?;
        self.requested = paths;
        Ok(())
    }

    fn files_pending(&self) -> bool {
        !self.requested.is_empty()
    }

    fn prefetched_dir(&self, index: usize, rel: &Path) -> Option<&[Observed]> {
        let (path, listing) = self.directories.get(index)?;
        if path != rel {
            return None;
        }
        let listing = listing.as_ref().ok()?;
        (!listing.spilled()).then_some(&listing.entries)
    }

    fn observe(&mut self, rel: &Path) -> Result<Option<Observed>, SyncError> {
        // A tree source sends the root and ignore file immediately after
        // negotiation. Named operands use the explicit entry lookup instead.
        if !rel.as_os_str().is_empty() {
            return self.observe_entry(rel);
        }
        match self.recv(rel)? {
            Message::Observed { entry } => Ok(Some(observed_from_wire(entry, rel, false)?)),
            Message::FileError { message } => Err(SyncError::at(rel, message)),
            other => Err(SyncError::at(
                rel,
                format!("unexpected wire message: {other:?}"),
            )),
        }
    }
    fn observe_entry(&mut self, rel: &Path) -> Result<Option<Observed>, SyncError> {
        self.send(
            &Message::ObserveEntry {
                rel: path_bytes(rel),
            },
            rel,
        )?;
        match self.recv(rel)? {
            Message::Listing { entries, error } => {
                if let Some(message) = error {
                    return Err(SyncError::at(rel, message));
                }
                match entries.into_iter().next() {
                    Some(entry) => Ok(Some(entry_from_wire(entry, rel)?)),
                    None => Ok(None),
                }
            }
            other => Err(SyncError::at(
                rel,
                format!("unexpected wire message: {other:?}"),
            )),
        }
    }
    fn root_ignore_rules(&mut self, source_rel: &Path) -> Result<Vec<FilterRule>, SyncError> {
        if !source_rel.as_os_str().is_empty() {
            self.send(
                &Message::ReadIgnore {
                    rel: path_bytes(source_rel),
                },
                source_rel,
            )?;
        }
        match self.recv(source_rel)? {
            Message::IgnoreFile { data } => match data {
                Some(bytes) => parse_ignore_rules(&bytes, &source_rel.join(".syignore")),
                None => Ok(Vec::new()),
            },
            Message::FileError { message } => Err(SyncError::at(source_rel, message)),
            other => Err(SyncError::at(
                source_rel,
                format!("unexpected wire message: {other:?}"),
            )),
        }
    }
    fn enable_directory_readahead(&mut self) {
        self.readahead = true;
    }

    fn list_dir(&mut self, rel: &Path) -> Result<Vec<Observed>, SyncError> {
        self.listing(rel, &self.cancelled.clone())?.collect()
    }
    fn listing(&mut self, rel: &Path, cancelled: &AtomicBool) -> Result<Listing, SyncError> {
        if self.directories.is_empty() {
            self.send(
                &Message::ListDir {
                    rel: path_bytes(rel),
                    readahead: self.readahead,
                },
                rel,
            )?;
            // Drain the complete page before any intervening file request.
            // A streamed directory always ends the page. Its entries go
            // straight to the ordered spool, never the readahead cache.
            let mut bytes = 0;
            loop {
                let (reply, len) = self.io.borrow_mut().read_sized().map_err(|error| {
                    SyncError::at(rel, format!("cannot read directory page: {error}"))
                })?;
                match reply {
                    Message::DirectoryEnd => break,
                    Message::Directory { rel: path, listing }
                        if bytes < DIRECTORY_BYTES
                            && self.directories.len() < DIRECTORY_PAGE
                            && (self.readahead || self.directories.is_empty()) =>
                    {
                        bytes += len;
                        let path = PathBuf::from(OsString::from_vec(path));
                        let listing = decode_listing(&path, listing).map(Listing::memory);
                        self.directories.push_back((path, listing));
                    }
                    Message::WideStart { rel: path }
                        if bytes < DIRECTORY_BYTES
                            && self.directories.len() < DIRECTORY_PAGE
                            && (self.readahead || self.directories.is_empty()) =>
                    {
                        let path = path_from_bytes(&path);
                        let mut ordered = OrderedListing::new();
                        let listing = loop {
                            if cancelled.load(Ordering::Acquire) {
                                return Err(SyncError::at(&path, "cancelled"));
                            }
                            match self.recv(&path)? {
                                Message::WideChunk(entries)
                                    if !entries.is_empty()
                                        && entries.len() <= crate::engine::WINDOW_ENTRIES =>
                                {
                                    for entry in entries {
                                        ordered.push(&path, entry_from_wire(entry, &path)?)?;
                                    }
                                }
                                Message::WideEnd { count } => {
                                    break ordered.finish(&path, count, cancelled)?
                                }
                                _ => return Err(SyncError::at(&path, "invalid directory stream")),
                            }
                        };
                        if !matches!(self.recv(&path)?, Message::DirectoryEnd) {
                            return Err(SyncError::at(&path, "unterminated directory page"));
                        }
                        self.directories.push_back((path, Ok(listing)));
                        break;
                    }
                    _ => return Err(SyncError::at(rel, "invalid directory page")),
                }
            }
        }
        let Some((path, listing)) = self.directories.pop_front() else {
            return Err(SyncError::at(rel, "empty directory page"));
        };
        if path != rel {
            return Err(SyncError::at(rel, "directory reply order mismatch"));
        }
        // Surface a later discovery error only when the engine reaches it.
        listing
    }
    fn open_file(
        &mut self,
        rel: &Path,
        observed: &Observed,
    ) -> Result<Box<dyn SourceInput>, SyncError> {
        if let Some(expected) = self.requested.pop_front() {
            if expected != rel {
                return Err(SyncError::at(rel, "file reply order mismatch"));
            }
        } else {
            self.send(
                &Message::GetFiles(vec![FileRequest::new(rel.to_owned(), observed)]),
                rel,
            )?;
        }
        match self.recv(rel)? {
            Message::FileStart {
                identity,
                size,
                compressed,
            } => {
                if size != observed.size {
                    return Err(SyncError::at(rel, "source file size changed before read"));
                }
                if let Some(expected) = observed.identity {
                    if expected != identity {
                        return Err(SyncError::at(
                            rel,
                            "source file identity changed before read",
                        ));
                    }
                }
                Ok(Box::new(RemoteInput {
                    io: Rc::clone(&self.io),
                    rel: rel.to_path_buf(),
                    start_identity: identity,
                    pending: Vec::new(),
                    position: 0,
                    end: None,
                    hasher: blake3::Hasher::new(),
                    compressed,
                }))
            }
            Message::FileError { message } => Err(SyncError::at(rel, message)),
            other => Err(SyncError::at(
                rel,
                format!("unexpected wire message: {other:?}"),
            )),
        }
    }
    fn supports_delta(&self) -> bool {
        true
    }
    fn try_delta(
        &mut self,
        rel: &Path,
        observed: &Observed,
        basis: &mut File,
        stage: &mut File,
    ) -> Option<Result<u64, SyncError>> {
        let dest_meta = basis.metadata().ok()?;
        let dest_len = dest_meta.len();
        if !dest_meta.is_file()
            || dest_len == 0
            || dest_len > MAX_DELTA_BYTES
            || observed.size > MAX_DELTA_BYTES
        {
            return None;
        }
        let block = delta_block_size(dest_len);
        let entries = match build_signature(basis, dest_len, block, rel, &self.cancelled) {
            Ok(entries) => entries,
            Err(error) => return Some(Err(error)),
        };
        if let Err(error) = self.send(
            &Message::SendSignature {
                rel: path_bytes(rel),
                identity: observed.identity,
                size: observed.size,
                block_size: block as u32,
                entries,
            },
            rel,
        ) {
            // The stream is broken or desynchronized; falling back
            // to a whole-file `open_file` would read from a dead
            // protocol and produce garbage or a hang.
            return Some(Err(error));
        }
        let mut buffer = vec![0u8; MAX_CHUNK_BYTES];
        let mut total: u64 = 0;
        let mut hasher = blake3::Hasher::new();
        let result = loop {
            if self.cancelled.load(Ordering::Acquire) {
                break Err(SyncError::at(rel, "cancelled"));
            }
            let message = match self.recv(rel) {
                Ok(Message::ZeroChunk) => Ok(Message::DeltaData {
                    data: vec![0; MAX_CHUNK_BYTES],
                }),
                message => message,
            };
            match message {
                Ok(Message::DeltaData { data }) => {
                    if data.is_empty()
                        || data.len() > MAX_CHUNK_BYTES
                        || data.len() as u64 > observed.size - total
                    {
                        break Err(SyncError::at(rel, "invalid delta chunk length"));
                    }
                    if let Err(error) = write_stage_chunk(stage, &data, total, observed.size) {
                        break Err(SyncError::at(rel, format!("delta write failed: {error}")));
                    }
                    hasher.update(&data);
                    total += data.len() as u64;
                }
                Ok(Message::DeltaCopy { offset, len }) => {
                    if len == 0
                        || len > observed.size - total
                        || offset.checked_add(len).is_none_or(|end| end > dest_len)
                    {
                        break Err(SyncError::at(rel, "delta copy range out of bounds"));
                    }
                    if let Err(error) = basis.seek(SeekFrom::Start(offset)) {
                        break Err(SyncError::at(rel, format!("delta seek failed: {error}")));
                    }
                    let mut remaining = len;
                    let mut copy_error = None;
                    while remaining > 0 {
                        if self.cancelled.load(Ordering::Acquire) {
                            copy_error = Some(SyncError::at(rel, "cancelled"));
                            break;
                        }
                        let want = remaining.min(buffer.len() as u64) as usize;
                        let read = match basis.read(&mut buffer[..want]) {
                            Ok(0) => {
                                copy_error =
                                    Some(SyncError::at(rel, "delta copy range changed size"));
                                break;
                            }
                            Ok(read) => read,
                            Err(error) => {
                                copy_error =
                                    Some(SyncError::at(rel, format!("delta read failed: {error}")));
                                break;
                            }
                        };
                        if let Err(error) =
                            write_stage_chunk(stage, &buffer[..read], total, observed.size)
                        {
                            copy_error =
                                Some(SyncError::at(rel, format!("delta write failed: {error}")));
                            break;
                        }
                        hasher.update(&buffer[..read]);
                        remaining -= read as u64;
                    }
                    if let Some(error) = copy_error {
                        break Err(error);
                    }
                    total += len;
                }
                Ok(Message::DeltaEnd {
                    total: expected,
                    hash,
                }) => {
                    break if expected == observed.size
                        && total == expected
                        && hash == *hasher.finalize().as_bytes()
                    {
                        Ok(total)
                    } else {
                        Err(SyncError::at(rel, "source file digest or size mismatch"))
                    };
                }
                Ok(Message::FileError { message }) => break Err(SyncError::at(rel, message)),
                Ok(other) => {
                    break Err(SyncError::at(
                        rel,
                        format!("unexpected wire message: {other:?}"),
                    ));
                }
                Err(error) => break Err(error),
            }
        };
        Some(result)
    }
    fn remove_source_file(
        &mut self,
        rel: &Path,
        expected: &SourceStamp,
        digest: [u8; 32],
    ) -> Result<(), SyncError> {
        self.send(
            &Message::RemoveSource {
                rel: path_bytes(rel),
                expected: expected.clone(),
                digest,
            },
            rel,
        )?;
        match self.recv(rel)? {
            Message::RemoveOk => Ok(()),
            Message::FileError { message } => Err(SyncError::at(rel, message)),
            other => Err(SyncError::at(
                rel,
                format!("unexpected wire message: {other:?}"),
            )),
        }
    }
    fn read_link(&mut self, rel: &Path) -> Result<PathBuf, SyncError> {
        self.send(
            &Message::ReadLink {
                rel: path_bytes(rel),
            },
            rel,
        )?;
        match self.recv(rel)? {
            Message::LinkTarget { target } => Ok(path_from_bytes(&target)),
            Message::FileError { message } => Err(SyncError::at(rel, message)),
            other => Err(SyncError::at(
                rel,
                format!("unexpected wire message: {other:?}"),
            )),
        }
    }
}

// A source error terminates the request, not just this file. A transport
// error must propagate without attempting another write on the broken pipe.
fn stream_files<R: Read, W: Write>(
    io: &mut FrameIo<R, W>,
    root: &Path,
    files: Vec<FileRequest>,
    compress: bool,
) -> io::Result<()> {
    if files.is_empty()
        || files.len() > BATCH_FILES
        || (files.len() > 1
            && files.iter().fold(0u64, |sum, f| sum.saturating_add(f.size)) > BATCH_BYTES)
    {
        return Err(invalid_data("invalid file request batch"));
    }
    let mut buffer = vec![0u8; MAX_CHUNK_BYTES];
    for request in files {
        let rel = path_from_bytes(&request.rel);
        let mut file = match open_root_relative_file(root, &rel) {
            Ok(file) => file,
            Err(error) => {
                return io.write_message(&Message::FileError {
                    message: error.message,
                })
            }
        };
        let snapshot = |file: &File| {
            let meta = file.metadata()?;
            Ok::<_, io::Error>((
                metadata_identity(&meta),
                meta.len(),
                crate::engine::time_parts(meta.modified()?),
                meta.is_file(),
            ))
        };
        let before = match snapshot(&file) {
            Ok(meta) => meta,
            Err(error) => {
                return io.write_message(&Message::FileError {
                    message: format!("cannot inspect source file: {error}"),
                })
            }
        };
        let (identity, size, modified, regular) = before;
        if !regular
            || size != request.size
            || modified != request.modified
            || request
                .identity
                .is_some_and(|expected| expected != identity)
        {
            return io.write_message(&Message::FileError {
                message: "source file changed before read".into(),
            });
        }
        io.write_message(&Message::FileStart {
            identity,
            size,
            compressed: compress,
        })?;
        let mut hasher = blake3::Hasher::new();
        let mut remaining = size;
        while remaining > 0 {
            let count = remaining.min(buffer.len() as u64) as usize;
            let chunk = &mut buffer[..count];
            if let Err(error) = file.read_exact(chunk) {
                return io.write_message(&Message::FileError {
                    message: format!("cannot read source file: {error}"),
                });
            }
            remaining -= count as u64;
            hasher.update(chunk);
            if zero_chunk(chunk) {
                io.write_message(&Message::ZeroChunk)?;
                continue;
            }
            let data = if compress {
                match zstd::encode_all(&chunk[..], 3) {
                    Ok(encoded) => encoded,
                    Err(error) => {
                        return io.write_message(&Message::FileError {
                            message: format!("cannot compress chunk: {error}"),
                        })
                    }
                }
            } else {
                chunk.to_vec()
            };
            io.write_message(&Message::Chunk { data })?;
        }
        if snapshot(&file).ok() != Some(before) {
            return io.write_message(&Message::FileError {
                message: "source file changed during read".into(),
            });
        }
        io.write_message(&Message::FileEnd {
            identity,
            hash: *hasher.finalize().as_bytes(),
        })?;
    }
    io.writer.flush()
}

fn serve_delta<R: Read, W: Write>(
    io: &mut FrameIo<R, W>,
    root: &Path,
    rel: &Path,
    expected_identity: Option<FileIdentity>,
    expected_size: u64,
    block_size: u32,
    entries: Vec<SignatureEntry>,
) -> io::Result<()> {
    if !(1024..=65536).contains(&block_size) {
        return io.write_message(&Message::FileError {
            message: "invalid delta block size".into(),
        });
    }
    let mut file = match open_root_relative_file(root, rel) {
        Ok(file) => file,
        Err(error) => {
            return io.write_message(&Message::FileError {
                message: format!("cannot open source file: {}", error.message),
            });
        }
    };
    let before = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => {
            return io.write_message(&Message::FileError {
                message: format!("cannot inspect source file: {error}"),
            });
        }
    };
    if before.len() != expected_size
        || expected_identity.is_some_and(|expected| expected != metadata_identity(&before))
    {
        return io.write_message(&Message::FileError {
            message: "source file changed before read".into(),
        });
    }
    let before_modified = before.modified().ok();
    if expected_size > MAX_DELTA_BYTES
        || entries.len() > (MAX_DELTA_BYTES as usize / delta_block_size(MAX_DELTA_BYTES))
    {
        return io.write_message(&Message::FileError {
            message: "file or signature too large for delta transfer".into(),
        });
    }
    let mut signature = DeltaSignature::new();
    for entry in entries {
        signature
            .entry(entry.weak)
            .or_default()
            .push((entry.offset, entry.strong));
    }
    // A compact run of copy instructions can describe an entire file
    // without filling BufWriter. Let reconstruction overlap the scan.
    let mut buffered_copy_bytes = 0;
    let mut write_op = |op: DeltaOp<'_>| match op {
        DeltaOp::Data(data) => {
            for chunk in data.chunks(MAX_CHUNK_BYTES) {
                if zero_chunk(chunk) {
                    io.write_message(&Message::ZeroChunk)?;
                } else {
                    io.write_message(&Message::DeltaData {
                        data: chunk.to_vec(),
                    })?;
                }
            }
            Ok(())
        }
        DeltaOp::Copy { offset, len } => {
            io.write_message(&Message::DeltaCopy { offset, len })?;
            buffered_copy_bytes += len;
            if buffered_copy_bytes >= 1024 * 1024 {
                io.writer.flush()?;
                buffered_copy_bytes = 0;
            }
            Ok(())
        }
    };
    let mut write_failed = false;
    let hash = match stream_delta(
        &mut file,
        expected_size,
        block_size as usize,
        &signature,
        |op| write_op(op).inspect_err(|_| write_failed = true),
    ) {
        Ok(hash) => hash,
        Err(error) if write_failed => return Err(error),
        Err(error) => {
            return io.write_message(&Message::FileError {
                message: format!("cannot read source file: {error}"),
            })
        }
    };
    match file.metadata() {
        Ok(after)
            if metadata_identity(&after) == metadata_identity(&before)
                && after.len() == before.len()
                && after.modified().ok() == before_modified => {}
        _ => {
            return io.write_message(&Message::FileError {
                message: "source file changed during read".into(),
            });
        }
    }
    io.write_message(&Message::DeltaEnd {
        total: expected_size,
        hash: *hash.as_bytes(),
    })
}

// Retain only a bounded prefix of the next DFS paths between requests.
// Dropping the tail costs a request, never a listing: the destination
// supplies the next path whenever the prediction runs out.
#[derive(Default)]
struct DirectoryWalk {
    pending: VecDeque<PathBuf>,
    bytes: usize,
}

impl DirectoryWalk {
    fn pop(&mut self) -> Option<PathBuf> {
        let path = self.pending.pop_back()?;
        self.bytes -= path.as_os_str().len();
        Some(path)
    }

    fn descend(&mut self, rel: &Path, entries: &[Observed]) {
        for entry in entries.iter().rev().filter(|e| e.kind == Kind::Directory) {
            let path = rel.join(&entry.name);
            let len = path.as_os_str().len();
            while self.bytes + len > DIRECTORY_BYTES || self.pending.len() == 4096 {
                let Some(last) = self.pending.pop_front() else {
                    break;
                };
                self.bytes -= last.as_os_str().len();
            }
            if len <= DIRECTORY_BYTES {
                self.bytes += len;
                self.pending.push_back(path);
            }
        }
    }
}

fn send_ignore<R: Read, W: Write>(
    io: &mut FrameIo<R, W>,
    root: &Path,
    rel: &Path,
) -> io::Result<()> {
    match read_root_ignore_bytes(root, rel) {
        Ok(data) => io.write_message(&Message::IgnoreFile { data }),
        Err(error) => io.write_message(&Message::FileError {
            message: error.message,
        }),
    }
}

fn serve_loop<R: Read, W: Write>(
    io: &mut FrameIo<R, W>,
    root: &Path,
    options: &Options,
    tree: bool,
) -> io::Result<Option<Message>> {
    let preserve_xattrs = options.preserve_xattrs;
    let preserve_acls = options.preserve_acls;
    if tree {
        let rel = Path::new("");
        match crate::engine::observe_root_relative(root, rel, preserve_xattrs, preserve_acls) {
            Ok(observed) => {
                io.write_message(&Message::Observed {
                    entry: entry_to_wire(&observed),
                })?;
                send_ignore(io, root, rel)?;
            }
            Err(error) => io.write_message(&Message::FileError {
                message: error.message,
            })?,
        }
    }
    let mut walk = DirectoryWalk::default();
    loop {
        let request = io.read_message()?;
        if options.cancelled.load(Ordering::Acquire) {
            return Err(io::Error::other("cancelled"));
        }
        match request {
            Message::ListDir { rel, readahead } => {
                let mut path = path_from_bytes(&rel);
                if !readahead || walk.pop().as_ref() != Some(&path) {
                    walk = DirectoryWalk::default();
                }
                let mut bytes = 0;
                for index in 0..DIRECTORY_PAGE {
                    let listing = match scan_immediate(
                        root,
                        &path,
                        preserve_xattrs,
                        preserve_acls,
                        &options.cancelled,
                    ) {
                        Ok(mut listing) if listing.spilled() => {
                            // Discard predictions: this directory may contain
                            // children before any previously queued sibling.
                            walk = DirectoryWalk::default();
                            io.write_message(&Message::WideStart {
                                rel: path_bytes(&path),
                            })?;
                            let mut count = 0;
                            loop {
                                if options.cancelled.load(Ordering::Acquire) {
                                    return Err(io::Error::other("cancelled"));
                                }
                                let mut index = listing.entries.len();
                                listing
                                    .refill(&mut index)
                                    .map_err(|error| io::Error::other(error.to_string()))?;
                                if listing.entries.is_empty() {
                                    break;
                                }
                                count += listing.entries.len() as u64;
                                io.write_message(&Message::WideChunk(
                                    listing.entries.iter().map(entry_to_wire).collect(),
                                ))?;
                            }
                            io.write_message(&Message::WideEnd { count })?;
                            break;
                        }
                        Ok(listing) => {
                            if readahead {
                                walk.descend(&path, &listing.entries);
                            }
                            Ok(listing.entries.iter().map(entry_to_wire).collect())
                        }
                        Err(error) => Err(error.message),
                    };
                    let failed = listing.is_err();
                    bytes += io.write_sized(&Message::Directory {
                        rel: path_bytes(&path),
                        listing,
                    })?;
                    if failed || bytes >= DIRECTORY_BYTES || index + 1 == DIRECTORY_PAGE {
                        break;
                    }
                    let Some(next) = walk.pop() else { break };
                    path = next;
                }
                io.write_message(&Message::DirectoryEnd)?;
            }
            Message::ObserveEntry { rel } => {
                let rel_path = path_from_bytes(&rel);
                match crate::engine::observe_entry_root_relative(
                    root,
                    &rel_path,
                    preserve_xattrs,
                    preserve_acls,
                ) {
                    Ok(Some(observed)) => io.write_message(&Message::Listing {
                        entries: vec![entry_to_wire(&observed)],
                        error: None,
                    })?,
                    Ok(None) => io.write_message(&Message::Listing {
                        entries: Vec::new(),
                        error: None,
                    })?,
                    Err(error) => io.write_message(&Message::Listing {
                        entries: Vec::new(),
                        error: Some(error.message),
                    })?,
                }
            }
            Message::ReadIgnore { rel } => send_ignore(io, root, &path_from_bytes(&rel))?,
            Message::GetFiles(files) => stream_files(io, root, files, options.compress)?,
            Message::SendSignature {
                rel,
                identity,
                size,
                block_size,
                entries,
            } => serve_delta(
                io,
                root,
                &path_from_bytes(&rel),
                identity,
                size,
                block_size,
                entries,
            )?,
            Message::RemoveSource {
                rel,
                expected,
                digest,
            } if options.remove_source_files && !options.dry_run => {
                let rel_path = path_from_bytes(&rel);
                let reply = match remove_root_relative_entry(root, &rel_path, &expected, digest) {
                    Ok(()) => Message::RemoveOk,
                    Err(error) => Message::FileError {
                        message: format!("cannot remove source file: {}", error.message),
                    },
                };
                io.write_message(&reply)?;
            }
            Message::ReadLink { rel } => {
                let rel_path = path_from_bytes(&rel);
                match read_root_relative_link(root, &rel_path) {
                    Ok(target) => io.write_message(&Message::LinkTarget {
                        target: path_bytes(&target),
                    })?,
                    Err(error) => io.write_message(&Message::FileError {
                        message: format!("cannot read symlink target: {}", error.message),
                    })?,
                }
            }
            Message::Close => return Ok(None),
            outcome @ Message::Outcome { .. } => return Ok(Some(outcome)),
            _ => return Err(invalid_data("unexpected wire request")),
        }
    }
}

fn outcome_message(outcome: &Outcome) -> Message {
    Message::Outcome {
        stats: StatsWire::from(&outcome.stats),
        error: outcome.error.as_ref().map(|error| ErrorWire {
            path: path_bytes(&error.path),
            message: error.message.clone(),
        }),
    }
}

fn outcome_from_wire(stats: StatsWire, error: Option<ErrorWire>) -> Outcome {
    Outcome {
        stats: Stats::from(&stats),
        error: error.map(|error| SyncError {
            path: path_from_bytes(&error.path),
            message: error.message,
        }),
    }
}

fn error_outcome(message: impl Into<String>) -> Outcome {
    Outcome {
        stats: Stats::default(),
        error: Some(SyncError::at(Path::new(""), message)),
    }
}

pub fn run_stdio_blocking() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut io = FrameIo {
        reader: io::BufReader::new(stdin.lock()),
        writer: io::BufWriter::new(stdout.lock()),
    };
    let hello = io.read_message()?;
    let Message::Hello {
        version,
        direction,
        root,
        options,
        single_file,
        dest_file_name,
    } = hello
    else {
        io.write_message(&Message::Error {
            message: "expected wire hello".into(),
        })?;
        return Ok(());
    };
    if version != VERSION {
        io.write_message(&Message::Error {
            message: format!("unsupported wire version {version}"),
        })?;
        return Ok(());
    }
    let single_file = match single_file {
        Some(bytes) => match validate_wire_name(&bytes) {
            Ok(name) => Some(name),
            Err(message) => {
                io.write_message(&Message::Error { message })?;
                return Ok(());
            }
        },
        None => None,
    };
    let dest_file_name = match dest_file_name {
        Some(bytes) => match validate_wire_name(&bytes) {
            Ok(name) => Some(name),
            Err(message) => {
                io.write_message(&Message::Error { message })?;
                return Ok(());
            }
        },
        None => None,
    };
    let root_path = path_from_bytes(&root);
    let options = Options::from(&options);
    match direction {
        DIRECTION_PULL => {
            match std::fs::symlink_metadata(&root_path) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                Ok(_) => {
                    io.write_message(&Message::Error {
                        message: "source root is not a directory".into(),
                    })?;
                    return Ok(());
                }
                Err(error) => {
                    io.write_message(&Message::Error {
                        message: format!("cannot inspect source root: {error}"),
                    })?;
                    return Ok(());
                }
            }
            io.write_message(&Message::HelloOk)?;
            if serve_loop(&mut io, &root_path, &options, single_file.is_none())?.is_some() {
                return Err(invalid_data("expected pull close").into());
            }
            io.write_message(&Message::Close)?;
            Ok(())
        }
        DIRECTION_PUSH => {
            io.write_message(&Message::HelloOk)?;
            let mut access = RemoteAccess::new(io.reader, io.writer);
            let outcome = match single_file {
                Some(name) => run_single_file(
                    &mut access,
                    &root_path,
                    &name,
                    dest_file_name.as_deref(),
                    options,
                ),
                None => run_remote(&mut access, &root_path, None, options),
            };
            access
                .send(&outcome_message(&outcome), Path::new(""))
                .map_err(|error| io::Error::other(error.message))?;
            if outcome.error.is_some() && !access.requested.is_empty() {
                // The PUSH source can still be writing a batch. Let it finish
                // and read our outcome instead of masking it with EPIPE.
                // Allow room for framing and zstd overhead, but never drain
                // an arbitrary amount of data from a misbehaving peer.
                let mut io = access.io.borrow_mut();
                let _ = io::copy(
                    &mut io.reader.by_ref().take(2 * BATCH_BYTES),
                    &mut io::sink(),
                );
            }
            Ok(())
        }
        _ => {
            io.write_message(&Message::Error {
                message: "unknown wire direction".into(),
            })?;
            Ok(())
        }
    }
}

#[derive(Debug, Clone)]
pub struct RemoteOperand {
    pub alias: String,
    pub user: Option<String>,
    pub path: String,
}

fn spawn_ssh(operand: &RemoteOperand) -> Result<Child, SyncError> {
    let mut args: Vec<OsString> = vec![OsString::from("-T")];
    if let Some(user) = &operand.user {
        args.push(OsString::from("-l"));
        args.push(OsString::from(user));
    }
    args.push(OsString::from("--"));
    args.push(OsString::from(&operand.alias));
    args.push(OsString::from("sy"));
    args.push(OsString::from("__serve"));
    Command::new("ssh")
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| SyncError::at(Path::new(""), format!("cannot start ssh: {error}")))
}

fn hello_io<R: Read, W: Write>(
    io: &mut FrameIo<R, W>,
    direction: u8,
    root: &Path,
    options: &Options,
    single: Option<(&std::ffi::OsStr, Option<&std::ffi::OsStr>)>,
) -> Result<(), SyncError> {
    io.write_message(&Message::Hello {
        version: VERSION,
        direction,
        root: path_bytes(root),
        options: WireOptions::from(options),
        single_file: single.map(|(name, _)| name.as_bytes().to_vec()),
        dest_file_name: single
            .and_then(|(_, dest_name)| dest_name)
            .map(|name| name.as_bytes().to_vec()),
    })
    .map_err(|error| SyncError::at(Path::new(""), format!("cannot send wire hello: {error}")))?;
    match io.read_message() {
        Ok(Message::HelloOk) => Ok(()),
        Ok(Message::Error { message }) => Err(SyncError::at(Path::new(""), message)),
        Ok(other) => Err(SyncError::at(
            Path::new(""),
            format!("unexpected wire hello reply: {other:?}"),
        )),
        Err(error) => Err(SyncError::at(
            Path::new(""),
            format!("cannot read wire hello reply: {error}"),
        )),
    }
}

fn finish_child(mut child: Child, mut outcome: Outcome) -> Outcome {
    // Always reap ssh, but retain the more specific transfer error if present.
    let status = child.wait();
    if outcome.error.is_none() {
        outcome.error = match status {
            Ok(status) if status.success() => None,
            Ok(status) => Some(SyncError::at(
                Path::new(""),
                format!("ssh failed: {status}"),
            )),
            Err(error) => Some(SyncError::at(
                Path::new(""),
                format!("cannot wait for ssh: {error}"),
            )),
        };
    }
    outcome
}

pub fn run_pull(operand: &RemoteOperand, dest_root: &Path, options: Options) -> Outcome {
    let mut child = match spawn_ssh(operand) {
        Ok(child) => child,
        Err(error) => {
            return Outcome {
                stats: Stats::default(),
                error: Some(error),
            };
        }
    };
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return finish_child(child, error_outcome("ssh pipes unavailable"));
    };
    let mut io = FrameIo {
        reader: io::BufReader::new(stdout),
        writer: io::BufWriter::new(stdin),
    };
    if let Err(error) = hello_io(
        &mut io,
        DIRECTION_PULL,
        Path::new(&operand.path),
        &options,
        None,
    ) {
        drop(io);
        return finish_child(
            child,
            Outcome {
                stats: Stats::default(),
                error: Some(error),
            },
        );
    }
    let mut access = RemoteAccess::new(io.reader, io.writer);
    access.cancelled = options.cancelled.clone();
    let outcome = run_remote(&mut access, dest_root, None, options);
    let outcome = access.close_pull(outcome);
    drop(access);
    finish_child(child, outcome)
}

struct SubdirAccess<'a, R: Read + 'static, W: Write + 'static> {
    inner: &'a mut RemoteAccess<R, W>,
    prefix: PathBuf,
}

impl<R: Read + 'static, W: Write + 'static> SubdirAccess<'_, R, W> {
    fn mapped(&self, rel: &Path) -> PathBuf {
        if rel.as_os_str().is_empty() {
            self.prefix.clone()
        } else {
            self.prefix.join(rel)
        }
    }
}

impl<R: Read + 'static, W: Write + 'static> SourceAccess for SubdirAccess<'_, R, W> {
    fn batches_files(&self) -> bool {
        true
    }

    fn request_files(&mut self, dir: &Path, mut files: Vec<FileRequest>) -> Result<(), SyncError> {
        for file in &mut files {
            file.rel = self
                .mapped(std::ffi::OsStr::from_bytes(&file.rel).as_ref())
                .into_os_string()
                .into_vec();
        }
        self.inner.request_files(&self.mapped(dir), files)
    }

    fn files_pending(&self) -> bool {
        self.inner.files_pending()
    }

    fn prefetched_dir(&self, index: usize, rel: &Path) -> Option<&[Observed]> {
        self.inner.prefetched_dir(index, &self.mapped(rel))
    }

    fn enable_directory_readahead(&mut self) {
        self.inner.enable_directory_readahead();
    }

    fn list_dir(&mut self, rel: &Path) -> Result<Vec<Observed>, SyncError> {
        let mapped = self.mapped(rel);
        self.inner.list_dir(&mapped)
    }

    fn listing(&mut self, rel: &Path, cancelled: &AtomicBool) -> Result<Listing, SyncError> {
        self.inner.listing(&self.mapped(rel), cancelled)
    }

    fn observe(&mut self, rel: &Path) -> Result<Option<Observed>, SyncError> {
        let mapped = self.mapped(rel);
        self.inner.observe(&mapped)
    }

    fn observe_entry(&mut self, rel: &Path) -> Result<Option<Observed>, SyncError> {
        let mapped = self.mapped(rel);
        self.inner.observe_entry(&mapped)
    }

    fn root_ignore_rules(&mut self, source_rel: &Path) -> Result<Vec<FilterRule>, SyncError> {
        let mapped = self.mapped(source_rel);
        self.inner.root_ignore_rules(&mapped)
    }

    fn open_file(
        &mut self,
        rel: &Path,
        observed: &Observed,
    ) -> Result<Box<dyn SourceInput>, SyncError> {
        let mapped = self.mapped(rel);
        self.inner.open_file(&mapped, observed)
    }

    fn supports_delta(&self) -> bool {
        self.inner.supports_delta()
    }

    fn try_delta(
        &mut self,
        rel: &Path,
        observed: &Observed,
        basis: &mut File,
        stage: &mut File,
    ) -> Option<Result<u64, SyncError>> {
        let mapped = self.mapped(rel);
        self.inner.try_delta(&mapped, observed, basis, stage)
    }

    fn read_link(&mut self, rel: &Path) -> Result<PathBuf, SyncError> {
        let mapped = self.mapped(rel);
        self.inner.read_link(&mapped)
    }

    fn remove_source_file(
        &mut self,
        rel: &Path,
        expected: &SourceStamp,
        digest: [u8; 32],
    ) -> Result<(), SyncError> {
        let mapped = self.mapped(rel);
        self.inner.remove_source_file(&mapped, expected, digest)
    }
}

pub fn run_pull_file(
    operand: &RemoteOperand,
    dest_root: &Path,
    dest_name: Option<OsString>,
    options: Options,
) -> Outcome {
    let operand_path = Path::new(&operand.path);
    let Some(file_name) = operand_path.file_name() else {
        return error_outcome("remote source has no final component");
    };
    let file_name = file_name.to_os_string();
    let parent = parent_or_current(operand_path).to_path_buf();
    let mut child = match spawn_ssh(operand) {
        Ok(child) => child,
        Err(error) => {
            return Outcome {
                stats: Stats::default(),
                error: Some(error),
            };
        }
    };
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return finish_child(child, error_outcome("ssh pipes unavailable"));
    };
    let mut io = FrameIo {
        reader: io::BufReader::new(stdout),
        writer: io::BufWriter::new(stdin),
    };
    if let Err(error) = hello_io(
        &mut io,
        DIRECTION_PULL,
        &parent,
        &options,
        Some((&file_name, None)),
    ) {
        drop(io);
        return finish_child(
            child,
            Outcome {
                stats: Stats::default(),
                error: Some(error),
            },
        );
    }
    let mut access = RemoteAccess::new(io.reader, io.writer);
    access.cancelled = options.cancelled.clone();
    let outcome = match access.observe_entry(Path::new(&file_name)) {
        Ok(Some(observed)) if observed.kind == Kind::Directory => {
            let target = match &dest_name {
                Some(name) => dest_root.join(name).join(&file_name),
                None => dest_root.join(&file_name),
            };
            let mut sub = SubdirAccess {
                inner: &mut access,
                prefix: PathBuf::from(&file_name),
            };
            run_remote(&mut sub, &target, Some(observed), options)
        }
        Ok(Some(observed)) => run_single_file_with_obs(
            &mut access,
            dest_root,
            &file_name,
            dest_name.as_deref(),
            observed,
            options,
        ),
        Ok(None) => Outcome {
            stats: Stats::default(),
            error: Some(SyncError::at(
                Path::new(&file_name),
                "remote source entry not found",
            )),
        },
        Err(error) => Outcome {
            stats: Stats::default(),
            error: Some(error),
        },
    };
    let outcome = access.close_pull(outcome);
    drop(access);
    finish_child(child, outcome)
}

// During PUSH the engine runs on the peer. Stop producing frames on
// cancellation so it sees EOF instead of a publishable file terminator.
struct PushWriter<'a, W> {
    inner: W,
    cancelled: &'a AtomicBool,
}

impl<W: Write> Write for PushWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(io::Error::other("cancelled"));
        }
        self.inner.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub fn run_push(
    source_root: &Path,
    operand: &RemoteOperand,
    dest_root: &Path,
    options: Options,
    single: Option<(OsString, Option<OsString>)>,
) -> Outcome {
    let mut child = match spawn_ssh(operand) {
        Ok(child) => child,
        Err(error) => {
            return Outcome {
                stats: Stats::default(),
                error: Some(error),
            };
        }
    };
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return finish_child(child, error_outcome("ssh pipes unavailable"));
    };
    let mut io = FrameIo {
        reader: io::BufReader::new(stdout),
        writer: io::BufWriter::new(PushWriter {
            inner: stdin,
            cancelled: &options.cancelled,
        }),
    };
    let single_arg = single
        .as_ref()
        .map(|(name, dest_name)| (name.as_os_str(), dest_name.as_deref()));
    if let Err(error) = hello_io(&mut io, DIRECTION_PUSH, dest_root, &options, single_arg) {
        drop(io);
        return finish_child(
            child,
            Outcome {
                stats: Stats::default(),
                error: Some(error),
            },
        );
    }
    let outcome = match serve_loop(&mut io, source_root, &options, single.is_none()) {
        Ok(Some(Message::Outcome { stats, error })) => outcome_from_wire(stats, error),
        Ok(_) => error_outcome("push agent ended without an outcome"),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
            // The destination may have reported a staging error while we
            // were still writing the file. Close stdin without retrying the
            // buffered frame, then prefer an explicit failure, never success.
            drop(io.writer.into_parts());
            let mut replies = FrameIo {
                reader: io.reader,
                writer: io::sink(),
            };
            let outcome = match replies.read_message() {
                Ok(Message::Outcome {
                    stats,
                    error: Some(remote),
                }) => outcome_from_wire(stats, Some(remote)),
                _ => error_outcome(error.to_string()),
            };
            drop(replies);
            return finish_child(child, outcome);
        }
        Err(error) => error_outcome(error.to_string()),
    };
    // Release both pipes before waiting: the agent may be draining an
    // interrupted batch after reporting its outcome.
    drop(io);
    finish_child(child, outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_delta_rejects_out_of_range_block_size() {
        for block_size in [0u32, 512, 65_537, u32::MAX] {
            let mut io = FrameIo {
                reader: io::Cursor::new(Vec::new()),
                writer: io::Cursor::new(Vec::new()),
            };
            serve_delta(
                &mut io,
                Path::new("/nonexistent"),
                Path::new("f"),
                None,
                0,
                block_size,
                Vec::new(),
            )
            .unwrap();
            let bytes = io.writer.into_inner();
            assert!(
                String::from_utf8_lossy(&bytes).contains("invalid delta block size"),
                "block_size {block_size} was not rejected"
            );
        }
    }

    #[test]
    fn changed_source_after_first_delta_frame_never_authorizes_publication() {
        struct GrowOnWrite {
            file: Option<File>,
            bytes: Vec<u8>,
        }
        impl Write for GrowOnWrite {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if let Some(file) = self.file.take() {
                    file.set_len(2 * 1024 * 1024)?;
                }
                self.bytes.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let root = std::env::temp_dir().join(format!("sy-delta-change-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let file = File::create(root.join("file")).unwrap();
        file.set_len(1024 * 1024).unwrap();
        let mut sender = FrameIo {
            reader: io::empty(),
            writer: GrowOnWrite {
                file: Some(file),
                bytes: Vec::new(),
            },
        };
        serve_delta(
            &mut sender,
            &root,
            Path::new("file"),
            None,
            1024 * 1024,
            1024,
            vec![],
        )
        .unwrap();
        std::fs::remove_dir_all(root).unwrap();
        let mut receiver = FrameIo {
            reader: sender.writer.bytes.as_slice(),
            writer: io::sink(),
        };
        assert!(matches!(
            receiver.read_message().unwrap(),
            Message::ZeroChunk | Message::DeltaData { .. }
        ));
        loop {
            match receiver.read_message().unwrap() {
                Message::ZeroChunk | Message::DeltaData { .. } => {}
                Message::FileError { message } => {
                    assert!(message.contains("changed during read"));
                    break;
                }
                _ => panic!("expected a terminal file error"),
            }
        }
        assert!(receiver.reader.is_empty());
    }

    #[test]
    fn pull_requires_a_clean_terminal_frame() {
        let mut frame = FrameIo {
            reader: io::empty(),
            writer: Vec::new(),
        };
        frame.write_message(&Message::Close).unwrap();
        let close = frame.writer;
        let mut trailing = close.clone();
        trailing.push(0);
        let length = (trailing.len() - 4) as u32;
        trailing[..4].copy_from_slice(&length.to_le_bytes());
        for reply in [
            &[][..],
            &close[..2],
            &close[..close.len() - 1],
            &trailing,
            &close,
        ] {
            let access = RemoteAccess::new(reply, Vec::new());
            let outcome = access.close_pull(Outcome {
                stats: Stats::default(),
                error: None,
            });
            assert_eq!(outcome.error.is_none(), reply == close);
            let mut source = FrameIo {
                reader: reply,
                writer: io::sink(),
            };
            assert_eq!(
                serve_loop(&mut source, Path::new(""), &Options::default(), false).is_ok(),
                reply == close
            );
        }
    }

    #[test]
    fn directory_requests_continue_at_the_page_boundary() {
        let root = std::env::temp_dir().join(format!("sy-dir-pages-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        for i in 0..DIRECTORY_PAGE + 1 {
            std::fs::create_dir(root.join(format!("d{i:04}"))).unwrap();
        }
        let mut requests = FrameIo {
            reader: io::empty(),
            writer: Vec::new(),
        };
        // The first page includes the root itself.
        for rel in [String::new(), format!("d{:04}", DIRECTORY_PAGE - 1)] {
            requests
                .write_message(&Message::ListDir {
                    rel: rel.into_bytes(),
                    readahead: true,
                })
                .unwrap();
        }
        requests.write_message(&Message::Close).unwrap();
        let mut server = FrameIo {
            reader: requests.writer.as_slice(),
            writer: Vec::new(),
        };
        serve_loop(&mut server, &root, &Options::default(), true).unwrap();
        std::fs::remove_dir_all(root).unwrap();

        let mut access = RemoteAccess::new(io::Cursor::new(server.writer), Vec::new());
        let root = Path::new("");
        assert_eq!(access.observe(root).unwrap().unwrap().kind, Kind::Directory);
        assert!(access.root_ignore_rules(root).unwrap().is_empty());
        assert!(access.io.borrow().writer.is_empty());
        access.enable_directory_readahead();
        let entries = access.list_dir(Path::new("")).unwrap();
        assert_eq!(entries.len(), DIRECTORY_PAGE + 1);
        for entry in entries {
            assert!(access.list_dir(Path::new(&entry.name)).unwrap().is_empty());
        }
        access.send(&Message::Close, Path::new("")).unwrap();
        assert_eq!(access.io.borrow().writer, requests.writer);
    }

    #[test]
    fn streamed_directory_requires_strict_order_count_and_both_terminators() {
        for (second, count, end, valid) in [
            (&b"z"[..], Some(2), true, true),
            (b"m", Some(2), true, false),
            (b"a", Some(2), true, false),
            (b"../x", Some(2), true, false),
            (b"z", Some(3), true, false),
            (b"z", None, true, false),
            (b"z", Some(2), false, false),
        ] {
            let mut frames = FrameIo {
                reader: io::empty(),
                writer: Vec::new(),
            };
            frames
                .write_message(&Message::WideStart { rel: vec![] })
                .unwrap();
            for name in [&b"m"[..], second] {
                frames
                    .write_message(&Message::WideChunk(vec![entry(name)]))
                    .unwrap();
            }
            if let Some(count) = count {
                frames.write_message(&Message::WideEnd { count }).unwrap();
            }
            if end {
                frames.write_message(&Message::DirectoryEnd).unwrap();
            }
            let mut access = RemoteAccess::new(io::Cursor::new(frames.writer), Vec::new());
            let result = access.list_dir(Path::new(""));
            assert_eq!(result.is_ok(), valid, "{result:?}");
        }
    }

    #[test]
    fn directory_page_defers_late_errors_and_requires_a_terminal_frame() {
        let mut replies = FrameIo {
            reader: io::empty(),
            writer: Vec::new(),
        };
        let mut child = entry(b"child");
        child.kind = 1;
        replies
            .write_message(&Message::Directory {
                rel: vec![],
                listing: Ok(vec![child]),
            })
            .unwrap();
        replies
            .write_message(&Message::Directory {
                rel: b"child".to_vec(),
                listing: Err("late discovery failure".into()),
            })
            .unwrap();
        let mut truncated = RemoteAccess::new(io::Cursor::new(replies.writer.clone()), Vec::new());
        truncated.enable_directory_readahead();
        assert!(truncated.list_dir(Path::new("")).is_err());

        replies.write_message(&Message::DirectoryEnd).unwrap();
        let mut access = RemoteAccess::new(io::Cursor::new(replies.writer), Vec::new());
        access.enable_directory_readahead();
        let entries = access.list_dir(Path::new("")).unwrap();
        assert_eq!(entries[0].name, "child");
        let sent = access.io.borrow().writer.len();
        let error = access.list_dir(Path::new("child")).unwrap_err();
        assert_eq!(error.path, Path::new("child"));
        assert_eq!(error.message, "late discovery failure");
        assert_eq!(access.io.borrow().writer.len(), sent);
    }

    #[test]
    fn batch_preserves_publication_order_on_source_change() {
        check_batch_failure(["a", "b", "c"], &[]);
        check_batch_failure(["a", "m", "z"], &["keep"]);
        check_batch_failure(["a/x", "b/y", "c/z"], &[]);
        check_batch_failure(["a/x", "b/y", "c/z"], &["a/keep", "b/keep"]);
    }

    fn check_batch_failure(names: [&str; 3], skipped: &[&str]) {
        let root = std::env::temp_dir().join(format!("sy-batch-change-{}", std::process::id()));
        let dest = root.join("dest");
        std::fs::create_dir(&root).unwrap();
        for name in names {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, name).unwrap();
        }
        for name in skipped {
            std::fs::write(root.join(name), b"same").unwrap();
        }
        let mut replies = FrameIo {
            reader: io::empty(),
            writer: Vec::new(),
        };
        replies
            .write_message(&Message::IgnoreFile { data: None })
            .unwrap();
        let mut requests = Vec::new();
        let dirs = std::iter::once(Path::new("")).chain(
            names
                .iter()
                .filter_map(|name| Path::new(name).parent())
                .filter(|path| !path.as_os_str().is_empty()),
        );
        for dir in dirs {
            let entries = crate::engine::list_immediate(&root, dir, false, false).unwrap();
            replies
                .write_message(&Message::Directory {
                    rel: path_bytes(dir),
                    listing: Ok(entries.iter().map(entry_to_wire).collect()),
                })
                .unwrap();
            requests.extend(
                entries
                    .iter()
                    .filter(|e| e.kind == Kind::File && e.name != "keep")
                    .map(|entry| FileRequest::new(dir.join(&entry.name), entry)),
            );
        }
        replies.write_message(&Message::DirectoryEnd).unwrap();
        File::open(root.join(names[1]))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        stream_files(&mut replies, &root, requests, false).unwrap();
        let mut access = RemoteAccess::new(io::Cursor::new(replies.writer), Vec::new());
        let root_entry =
            crate::engine::observe_root_relative(&root, Path::new(""), false, false).unwrap();
        for name in skipped {
            let path = dest.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"same").unwrap();
        }
        let options = Options {
            size_only: !skipped.is_empty(),
            ..Options::default()
        };
        let outcome = run_remote(&mut access, &dest, Some(root_entry), options);
        let error = outcome.error.unwrap();
        assert_eq!(error.path, Path::new(names[1]));
        assert!(error.message.contains("changed before read"));
        assert_eq!(outcome.stats.files_created, 1);
        assert_eq!(
            std::fs::read(dest.join(names[0])).unwrap(),
            names[0].as_bytes()
        );
        assert!(!dest.join(names[1]).exists());
        assert!(!dest.join(names[2].split('/').next().unwrap()).exists());
        assert_eq!(outcome.stats.files_skipped, skipped.len() as u64);
        let failed_parent = dest.join(names[1]).parent().unwrap().to_owned();
        for entry in std::fs::read_dir(failed_parent).unwrap() {
            let path = entry.unwrap().path();
            assert!(
                path == dest.join(names[0]) || skipped.iter().any(|name| path == dest.join(name))
            );
        }
        let sent = access.io.borrow();
        let mut wire = FrameIo {
            reader: sent.writer.as_slice(),
            writer: io::sink(),
        };
        assert!(matches!(
            wire.read_message().unwrap(),
            Message::ListDir { .. }
        ));
        assert!(
            matches!(wire.read_message().unwrap(), Message::GetFiles(files)
                if files.iter().map(|file| file.rel.as_slice()).eq(names.map(str::as_bytes)))
        );
        assert!(wire.reader.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn entry(name: &[u8]) -> EntryWire {
        EntryWire {
            name: name.to_vec(),
            kind: 0,
            size: 1,
            modified_seconds: 0,
            modified_nanoseconds: 0,
            mode: 0o644,
            nlink: 1,
            xattrs: Vec::new(),
            identity: None,
        }
    }

    #[test]
    fn wire_entry_names_reject_traversal() {
        for bad in [b"".as_slice(), b".", b"..", b"a/b", b"a\0b"] {
            assert!(
                entry_from_wire(entry(bad), Path::new("")).is_err(),
                "accepted invalid name {bad:?}"
            );
        }
        assert!(entry_from_wire(entry(b"ok.txt"), Path::new("")).is_ok());
    }

    #[test]
    fn wire_single_file_names_reject_traversal() {
        for bad in [b"".as_slice(), b".", b"..", b"a/b", b"a\0b"] {
            assert!(validate_wire_name(bad).is_err(), "accepted {bad:?}");
        }
        assert_eq!(
            validate_wire_name(b"ok.txt").unwrap(),
            OsString::from("ok.txt")
        );
    }
}
