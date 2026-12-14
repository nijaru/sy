//! Wire source for the destination-driven slice.
//!
//! One framed stdio channel carries directory listings, file streams and
//! outcomes. The destination side runs the shared destination-driven engine;
//! this module only adapts a remote source into that engine (PULL) or serves
//! a local source to a remote destination engine (PUSH).

use crate::engine::domain::{EntryIdentity, Timestamp};
use crate::rooted_fs::destination_driven::{
    list_immediate, open_destination_blocking, open_immediate, run_with_source,
    DestinationDrivenError, DestinationDrivenOptions, DestinationDrivenOutcome,
    DestinationDrivenStats, Observed, SliceKind, SourceAccess, SourceInput,
};
use crate::rooted_fs::RootedFs;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const VERSION: u32 = 2;
const MAX_BATCH_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FRAME_BYTES: u32 = 64 * 1024 * 1024;
const DIRECTION_PULL: u8 = 0;
const DIRECTION_PUSH: u8 = 1;
#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireOptions {
    dry_run: bool,
    preserve_times: bool,
    preserve_permissions: bool,
    ignore_times: bool,
    size_only: bool,
    modify_window: u64,
    ignore_existing: bool,
    existing_only: bool,
    update_only: bool,
}

impl From<&DestinationDrivenOptions> for WireOptions {
    fn from(options: &DestinationDrivenOptions) -> Self {
        Self {
            dry_run: options.dry_run,
            preserve_times: options.preserve_times,
            preserve_permissions: options.preserve_permissions,
            ignore_times: options.ignore_times,
            size_only: options.size_only,
            modify_window: options.modify_window,
            ignore_existing: options.ignore_existing,
            existing_only: options.existing_only,
            update_only: options.update_only,
        }
    }
}

impl From<&WireOptions> for DestinationDrivenOptions {
    fn from(options: &WireOptions) -> Self {
        Self {
            dry_run: options.dry_run,
            preserve_times: options.preserve_times,
            preserve_permissions: options.preserve_permissions,
            ignore_times: options.ignore_times,
            size_only: options.size_only,
            modify_window: options.modify_window,
            ignore_existing: options.ignore_existing,
            existing_only: options.existing_only,
            update_only: options.update_only,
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
    identity: Option<[u8; 32]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BatchFileWire {
    rel: Vec<u8>,
    identity: Option<[u8; 32]>,
    size: u64,
}

struct BufferedFile {
    identity: [u8; 32],
    data: Vec<u8>,
    hash: [u8; 32],
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StatsWire {
    files_scanned: u64,
    files_created: u64,
    files_updated: u64,
    files_skipped: usize,
    dirs_created: u64,
    bytes_transferred: u64,
    bytes_would_add: u64,
    bytes_would_change: u64,
}

impl From<&DestinationDrivenStats> for StatsWire {
    fn from(stats: &DestinationDrivenStats) -> Self {
        Self {
            files_scanned: stats.files_scanned,
            files_created: stats.files_created,
            files_updated: stats.files_updated,
            files_skipped: stats.files_skipped,
            dirs_created: stats.dirs_created,
            bytes_transferred: stats.bytes_transferred,
            bytes_would_add: stats.bytes_would_add,
            bytes_would_change: stats.bytes_would_change,
        }
    }
}

impl From<&StatsWire> for DestinationDrivenStats {
    fn from(stats: &StatsWire) -> Self {
        Self {
            files_scanned: stats.files_scanned,
            files_created: stats.files_created,
            files_updated: stats.files_updated,
            files_skipped: stats.files_skipped,
            dirs_created: stats.dirs_created,
            bytes_transferred: stats.bytes_transferred,
            bytes_would_add: stats.bytes_would_add,
            bytes_would_change: stats.bytes_would_change,
        }
    }
}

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
    },
    HelloOk,
    Error {
        message: String,
    },
    ListDir {
        rel: Vec<u8>,
    },
    Listing {
        entries: Vec<EntryWire>,
        error: Option<String>,
    },
    GetFile {
        rel: Vec<u8>,
        identity: Option<[u8; 32]>,
        size: u64,
    },
    BatchGet {
        files: Vec<BatchFileWire>,
    },
    FileStart {
        identity: [u8; 32],
        size: u64,
    },
    Chunk {
        data: Vec<u8>,
    },
    FileEnd {
        identity: [u8; 32],
        hash: [u8; 32],
    },
    FileError {
        message: String,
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
        let mut header = [0u8; 4];
        self.reader.read_exact(&mut header)?;
        let len = u32::from_le_bytes(header);
        if len > MAX_FRAME_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "destination slice frame too large",
            ));
        }
        let mut payload = vec![0u8; len as usize];
        self.reader.read_exact(&mut payload)?;
        postcard::from_bytes(&payload).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid destination slice frame: {error}"),
            )
        })
    }
    fn write_message(&mut self, message: &Message) -> io::Result<()> {
        let payload = postcard::to_allocvec(message).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cannot encode destination slice frame: {error}"),
            )
        })?;
        if payload.len() > MAX_FRAME_BYTES as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "destination slice frame too large",
            ));
        }
        self.writer
            .write_all(&(payload.len() as u32).to_le_bytes())?;
        self.writer.write_all(&payload)?;
        self.writer.flush()
    }
}

fn path_bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_bytes().to_vec()
}
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsString::from_vec(bytes.to_vec()))
}
fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
struct RemoteSourceAccess<R: Read, W: Write> {
    io: Rc<RefCell<FrameIo<R, W>>>,
    buffered: HashMap<PathBuf, Result<BufferedFile, String>>,
}

impl<R: Read, W: Write> RemoteSourceAccess<R, W> {
    fn new(reader: R, writer: W) -> Self {
        Self {
            io: Rc::new(RefCell::new(FrameIo { reader, writer })),
            buffered: HashMap::new(),
        }
    }
    fn send(&self, message: &Message, rel: &Path) -> Result<(), DestinationDrivenError> {
        self.io
            .borrow_mut()
            .write_message(message)
            .map_err(|error| {
                DestinationDrivenError::at(
                    rel,
                    format!("cannot send destination slice request: {error}"),
                )
            })
    }
    fn recv(&self, rel: &Path) -> Result<Message, DestinationDrivenError> {
        self.io.borrow_mut().read_message().map_err(|error| {
            DestinationDrivenError::at(rel, format!("cannot read destination slice reply: {error}"))
        })
    }
}

struct RemoteInput<R: Read, W: Write> {
    io: Rc<RefCell<FrameIo<R, W>>>,
    rel: PathBuf,
    start_identity: [u8; 32],
    pending: Vec<u8>,
    position: usize,
    end: Option<([u8; 32], [u8; 32])>,
    hasher: blake3::Hasher,
}

impl<R: Read, W: Write> SourceInput for RemoteInput<R, W> {
    fn read_chunk(&mut self, buffer: &mut [u8]) -> Result<usize, DestinationDrivenError> {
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
                DestinationDrivenError::at(&self.rel, format!("cannot read file chunk: {error}"))
            })?;
            match message {
                Message::Chunk { data } => {
                    self.hasher.update(&data);
                    self.pending = data;
                    self.position = 0;
                }
                Message::FileEnd { identity, hash } => {
                    self.end = Some((identity, hash));
                    return Ok(0);
                }
                Message::FileError { message } => {
                    return Err(DestinationDrivenError::at(&self.rel, message))
                }
                other => {
                    return Err(DestinationDrivenError::at(
                        &self.rel,
                        format!("unexpected destination slice message: {other:?}"),
                    ))
                }
            }
        }
    }
    fn finish(&mut self, source: &Observed) -> Result<(), DestinationDrivenError> {
        let Some((identity, hash)) = self.end else {
            return Err(DestinationDrivenError::at(
                &self.rel,
                "source file stream ended without completion",
            ));
        };
        if identity != self.start_identity {
            return Err(DestinationDrivenError::at(
                &self.rel,
                "source file identity changed during read",
            ));
        }
        if let Some(expected) = source.identity {
            if *expected.as_bytes() != identity {
                return Err(DestinationDrivenError::at(
                    &self.rel,
                    "source file identity changed during read",
                ));
            }
        }
        if hash != *self.hasher.finalize().as_bytes() {
            return Err(DestinationDrivenError::at(
                &self.rel,
                "source file digest mismatch",
            ));
        }
        Ok(())
    }
}

impl<R: Read, W: Write> SourceAccess for RemoteSourceAccess<R, W> {
    type Dir = PathBuf;
    type Input = RemoteInput<R, W>;
    fn root_dir(&mut self) -> Result<Self::Dir, DestinationDrivenError> {
        Ok(PathBuf::new())
    }
    fn list_dir(
        &mut self,
        rel: &Path,
        _directory: &Self::Dir,
    ) -> Result<Vec<Observed>, DestinationDrivenError> {
        self.send(
            &Message::ListDir {
                rel: path_bytes(rel),
            },
            rel,
        )?;
        match self.recv(rel)? {
            Message::Listing { entries, error } => {
                if let Some(message) = error {
                    return Err(DestinationDrivenError::at(rel, message));
                }
                let mut observed = Vec::with_capacity(entries.len());
                for entry in entries {
                    let kind = match entry.kind {
                        0 => SliceKind::File,
                        1 => SliceKind::Directory,
                        2 => SliceKind::Symlink,
                        _ => SliceKind::Special,
                    };
                    let modified =
                        Timestamp::new(entry.modified_seconds, entry.modified_nanoseconds)
                            .map_err(|_| {
                                DestinationDrivenError::at(rel, "invalid timestamp in listing")
                            })?;
                    let name = OsString::from_vec(entry.name);
                    if name.as_os_str().as_bytes().contains(&0)
                        || name.as_os_str().as_bytes().contains(&b'/')
                    {
                        return Err(DestinationDrivenError::at(rel, "invalid name in listing"));
                    }
                    observed.push(Observed::remote(
                        name,
                        kind,
                        entry.size,
                        modified,
                        entry.mode,
                        entry.identity.map(EntryIdentity::from_bytes),
                    ));
                }
                observed.sort_by(|left, right| {
                    left.name
                        .as_os_str()
                        .as_bytes()
                        .cmp(right.name.as_os_str().as_bytes())
                });
                Ok(observed)
            }
            other => Err(DestinationDrivenError::at(
                rel,
                format!("unexpected destination slice message: {other:?}"),
            )),
        }
    }
    fn open_dir(
        &mut self,
        rel: &Path,
        _parent: &Self::Dir,
        _observed: &Observed,
    ) -> Result<Self::Dir, DestinationDrivenError> {
        Ok(rel.to_path_buf())
    }
    fn prefetch_files(&mut self, files: &[(PathBuf, Observed)]) {
        let mut wanted: Vec<(PathBuf, Option<[u8; 32]>, u64)> = Vec::new();
        let mut total: u64 = 0;
        for (rel, observed) in files {
            if self.buffered.contains_key(rel) {
                continue;
            }
            let next_total = total.saturating_add(observed.size);
            if next_total > MAX_BATCH_BYTES {
                break;
            }
            total = next_total;
            wanted.push((
                rel.clone(),
                observed.identity.map(|identity| *identity.as_bytes()),
                observed.size,
            ));
        }
        if wanted.is_empty() {
            return;
        }
        let request = Message::BatchGet {
            files: wanted
                .iter()
                .map(|(rel, identity, size)| BatchFileWire {
                    rel: path_bytes(rel),
                    identity: *identity,
                    size: *size,
                })
                .collect(),
        };
        if self.send(&request, &wanted[0].0).is_err() {
            return;
        }
        let mut pending = 0usize;
        let mut current: Option<(bool, [u8; 32], Vec<u8>)> = None;
        while pending < wanted.len() {
            let message = { self.io.borrow_mut().read_message() };
            let message = match message {
                Ok(message) => message,
                Err(error) => {
                    let text = format!("cannot read batched file reply: {error}");
                    for (rel, _, _) in &wanted[pending..] {
                        self.buffered.insert(rel.clone(), Err(text.clone()));
                    }
                    return;
                }
            };
            match message {
                Message::FileStart { identity, size } => {
                    let (_, expected_identity, expected_size) = &wanted[pending];
                    let valid = size == *expected_size
                        && expected_identity.is_none_or(|expected| expected == identity);
                    current = Some((valid, identity, Vec::new()));
                }
                Message::Chunk { data } => {
                    if let Some((_, _, buffer)) = current.as_mut() {
                        buffer.extend_from_slice(&data);
                    }
                }
                Message::FileEnd { identity, hash } => {
                    let (rel, _, _) = &wanted[pending];
                    let rel = rel.clone();
                    let result = match current.take() {
                        Some((true, start_identity, data))
                            if start_identity == identity
                                && *blake3::hash(&data).as_bytes() == hash =>
                        {
                            Ok(BufferedFile {
                                identity,
                                data,
                                hash,
                            })
                        }
                        Some(_) => Err("source file changed during read".to_string()),
                        None => Err("batched file reply ended without start".to_string()),
                    };
                    self.buffered.insert(rel, result);
                    pending += 1;
                }
                Message::FileError { message } => {
                    let (rel, _, _) = &wanted[pending];
                    self.buffered.insert(rel.clone(), Err(message));
                    current = None;
                    pending += 1;
                }
                _ => {
                    let text = "unexpected message during batched file read".to_string();
                    for (rel, _, _) in &wanted[pending..] {
                        self.buffered.insert(rel.clone(), Err(text.clone()));
                    }
                    return;
                }
            }
        }
    }
    fn open_file(
        &mut self,
        rel: &Path,
        _parent: &Self::Dir,
        observed: &Observed,
    ) -> Result<Self::Input, DestinationDrivenError> {
        if let Some(buffered) = self.buffered.remove(rel) {
            return match buffered {
                Ok(file) => {
                    if file.data.len() as u64 != observed.size {
                        Err(DestinationDrivenError::at(
                            rel,
                            "source file changed during read",
                        ))
                    } else {
                        let mut hasher = blake3::Hasher::new();
                        hasher.update(&file.data);
                        Ok(RemoteInput {
                            io: Rc::clone(&self.io),
                            rel: rel.to_path_buf(),
                            start_identity: file.identity,
                            pending: file.data,
                            position: 0,
                            end: Some((file.identity, file.hash)),
                            hasher,
                        })
                    }
                }
                Err(message) => Err(DestinationDrivenError::at(rel, message)),
            };
        }
        self.send(
            &Message::GetFile {
                rel: path_bytes(rel),
                identity: observed.identity.map(|identity| *identity.as_bytes()),
                size: observed.size,
            },
            rel,
        )?;
        match self.recv(rel)? {
            Message::FileStart { identity, size } => {
                if size != observed.size {
                    return Err(DestinationDrivenError::at(
                        rel,
                        "source file size changed before read",
                    ));
                }
                if let Some(expected) = observed.identity {
                    if *expected.as_bytes() != identity {
                        return Err(DestinationDrivenError::at(
                            rel,
                            "source file identity changed before read",
                        ));
                    }
                }
                Ok(RemoteInput {
                    io: Rc::clone(&self.io),
                    rel: rel.to_path_buf(),
                    start_identity: identity,
                    pending: Vec::new(),
                    position: 0,
                    end: None,
                    hasher: blake3::Hasher::new(),
                })
            }
            Message::FileError { message } => Err(DestinationDrivenError::at(rel, message)),
            other => Err(DestinationDrivenError::at(
                rel,
                format!("unexpected destination slice message: {other:?}"),
            )),
        }
    }
}
fn entry_wire(observed: &Observed) -> EntryWire {
    let kind = match observed.kind {
        SliceKind::File => 0,
        SliceKind::Directory => 1,
        SliceKind::Symlink => 2,
        SliceKind::Special => 3,
    };
    EntryWire {
        name: observed.name.as_os_str().as_bytes().to_vec(),
        kind,
        size: observed.size,
        modified_seconds: observed.modified.seconds(),
        modified_nanoseconds: observed.modified.nanoseconds(),
        mode: observed.mode,
        identity: observed.identity.map(|identity| *identity.as_bytes()),
    }
}

fn stream_file<R: Read, W: Write>(
    io: &mut FrameIo<R, W>,
    root: &RootedFs,
    rel: &Path,
    expected_identity: Option<[u8; 32]>,
    expected_size: u64,
) -> io::Result<()> {
    let mut file = match open_immediate(root, rel) {
        Ok(file) => file,
        Err(error) => {
            return io.write_message(&Message::FileError {
                message: error.message,
            })
        }
    };
    let identity_of = |file: &std::fs::File| -> io::Result<([u8; 32], u64)> {
        let metadata = file.metadata()?;
        let identity = crate::endpoint::source_identity::metadata_identity(
            &metadata,
            crate::engine::domain::EntryKind::File,
        )
        .ok_or_else(|| invalid_data("source file has no identity"))?;
        Ok((*identity.as_bytes(), metadata.len()))
    };
    let (identity, size) = match identity_of(&file) {
        Ok(value) => value,
        Err(error) => {
            return io.write_message(&Message::FileError {
                message: error.to_string(),
            })
        }
    };
    if size != expected_size || expected_identity.is_some_and(|expected| expected != identity) {
        return io.write_message(&Message::FileError {
            message: "source file changed before read".into(),
        });
    }
    io.write_message(&Message::FileStart { identity, size })?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                let chunk = &buffer[..count];
                hasher.update(chunk);
                io.write_message(&Message::Chunk {
                    data: chunk.to_vec(),
                })?;
            }
            Err(error) => {
                return io.write_message(&Message::FileError {
                    message: format!("cannot read source file: {error}"),
                })
            }
        }
    }
    let (finished_identity, finished_size) = match identity_of(&file) {
        Ok(value) => value,
        Err(error) => {
            return io.write_message(&Message::FileError {
                message: error.to_string(),
            })
        }
    };
    if finished_identity != identity || finished_size != size {
        return io.write_message(&Message::FileError {
            message: "source file changed during read".into(),
        });
    }
    io.write_message(&Message::FileEnd {
        identity,
        hash: *hasher.finalize().as_bytes(),
    })
}

fn serve_source_loop<R: Read, W: Write>(
    io: &mut FrameIo<R, W>,
    root: &RootedFs,
) -> io::Result<Option<Message>> {
    loop {
        let message = match io.read_message() {
            Ok(message) => message,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error),
        };
        match message {
            Message::ListDir { rel } => {
                let rel_path = path_from_bytes(&rel);
                match list_immediate(root, &rel_path) {
                    Ok(entries) => io.write_message(&Message::Listing {
                        entries: entries.iter().map(entry_wire).collect(),
                        error: None,
                    })?,
                    Err(error) => io.write_message(&Message::Listing {
                        entries: Vec::new(),
                        error: Some(error.message),
                    })?,
                }
            }
            Message::GetFile {
                rel,
                identity,
                size,
            } => stream_file(io, root, &path_from_bytes(&rel), identity, size)?,
            Message::BatchGet { files } => {
                for file in files {
                    stream_file(
                        io,
                        root,
                        &path_from_bytes(&file.rel),
                        file.identity,
                        file.size,
                    )?;
                }
            }
            Message::Close => return Ok(None),
            outcome @ Message::Outcome { .. } => return Ok(Some(outcome)),
            _ => return Err(invalid_data("unexpected destination slice request")),
        }
    }
}
fn outcome_message(outcome: &DestinationDrivenOutcome) -> Message {
    Message::Outcome {
        stats: StatsWire::from(&outcome.stats),
        error: outcome.error.as_ref().map(|error| ErrorWire {
            path: path_bytes(&error.path),
            message: error.message.clone(),
        }),
    }
}

fn outcome_from_wire(stats: StatsWire, error: Option<ErrorWire>) -> DestinationDrivenOutcome {
    DestinationDrivenOutcome {
        stats: DestinationDrivenStats::from(&stats),
        error: error.map(|error| DestinationDrivenError {
            path: path_from_bytes(&error.path),
            message: error.message,
        }),
    }
}

fn error_outcome(message: impl Into<String>) -> DestinationDrivenOutcome {
    DestinationDrivenOutcome {
        stats: DestinationDrivenStats::default(),
        error: Some(DestinationDrivenError::at(Path::new(""), message)),
    }
}

pub fn run_stdio_blocking() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut io = FrameIo {
        reader: stdin.lock(),
        writer: stdout.lock(),
    };
    let hello = io.read_message()?;
    let Message::Hello {
        version,
        direction,
        root,
        options,
    } = hello
    else {
        io.write_message(&Message::Error {
            message: "expected destination slice hello".into(),
        })?;
        return Ok(());
    };
    if version != VERSION {
        io.write_message(&Message::Error {
            message: format!("unsupported destination slice version {version}"),
        })?;
        return Ok(());
    }
    let root_path = path_from_bytes(&root);
    let options = DestinationDrivenOptions::from(&options);
    match direction {
        DIRECTION_PULL => {
            let source = match RootedFs::open_local_source_blocking(root_path) {
                Ok(root) => root,
                Err(error) => {
                    io.write_message(&Message::Error {
                        message: error.to_string(),
                    })?;
                    return Ok(());
                }
            };
            io.write_message(&Message::HelloOk)?;
            serve_source_loop(&mut io, &source)?;
            Ok(())
        }
        DIRECTION_PUSH => {
            let mut destination = match open_destination_blocking(root_path) {
                Ok(root) => root,
                Err(error) => {
                    io.write_message(&Message::Error {
                        message: error.to_string(),
                    })?;
                    return Ok(());
                }
            };
            crate::rooted_fs::destination_driven::enable_shared_staging(&mut destination);
            io.write_message(&Message::HelloOk)?;
            let mut access = RemoteSourceAccess::new(io.reader, io.writer);
            let outcome = run_with_source(&destination, options, &mut access);
            let message = outcome_message(&outcome);
            let _ = access.send(&message, Path::new(""));
            Ok(())
        }
        _ => {
            io.write_message(&Message::Error {
                message: "unknown destination slice direction".into(),
            })?;
            Ok(())
        }
    }
}

fn ssh_arguments(
    alias: &OsStr,
    user: &Option<String>,
    connect_timeout: Option<u64>,
) -> Vec<OsString> {
    let mut args = vec![OsString::from("-T")];
    if let Some(user) = user {
        args.push(OsString::from("-l"));
        args.push(OsString::from(user));
    }
    if let Some(timeout) = connect_timeout {
        args.push(OsString::from("-o"));
        args.push(OsString::from(format!("ConnectTimeout={timeout}")));
    }
    args.push(OsString::from("--"));
    args.push(alias.to_os_string());
    args.push(OsString::from("sy"));
    args.push(OsString::from("__destination_serve"));
    args
}

fn spawn_ssh(
    alias: &str,
    user: &Option<String>,
    connect_timeout: Option<u64>,
) -> Result<Child, DestinationDrivenError> {
    Command::new("ssh")
        .args(ssh_arguments(OsStr::new(alias), user, connect_timeout))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| {
            DestinationDrivenError::at(Path::new(""), format!("cannot start ssh: {error}"))
        })
}

fn hello_io<R: Read, W: Write>(
    io: &mut FrameIo<R, W>,
    direction: u8,
    root: &Path,
    options: &DestinationDrivenOptions,
) -> Result<(), DestinationDrivenError> {
    io.write_message(&Message::Hello {
        version: VERSION,
        direction,
        root: path_bytes(root),
        options: WireOptions::from(options),
    })
    .map_err(|error| {
        DestinationDrivenError::at(
            Path::new(""),
            format!("cannot send destination slice hello: {error}"),
        )
    })?;
    match io.read_message() {
        Ok(Message::HelloOk) => Ok(()),
        Ok(Message::Error { message }) => Err(DestinationDrivenError::at(Path::new(""), message)),
        Ok(other) => Err(DestinationDrivenError::at(
            Path::new(""),
            format!("unexpected destination slice hello reply: {other:?}"),
        )),
        Err(error) => Err(DestinationDrivenError::at(
            Path::new(""),
            format!("cannot read destination slice hello reply: {error}"),
        )),
    }
}

fn finish_child(child: &mut Child) {
    match child.wait() {
        Ok(status) if status.success() => {}
        Ok(_) | Err(_) => {}
    }
}

pub(crate) fn run_pull_blocking(
    alias: &str,
    user: &Option<String>,
    connect_timeout: Option<u64>,
    remote_root: &Path,
    destination: &RootedFs,
    options: DestinationDrivenOptions,
) -> DestinationDrivenOutcome {
    let mut child = match spawn_ssh(alias, user, connect_timeout) {
        Ok(child) => child,
        Err(error) => {
            return DestinationDrivenOutcome {
                stats: DestinationDrivenStats::default(),
                error: Some(error),
            }
        }
    };
    let Some(stdin) = child.stdin.take() else {
        return error_outcome("ssh stdin unavailable");
    };
    let Some(stdout) = child.stdout.take() else {
        return error_outcome("ssh stdout unavailable");
    };
    let mut io = FrameIo {
        reader: stdout,
        writer: stdin,
    };
    if let Err(error) = hello_io(&mut io, DIRECTION_PULL, remote_root, &options) {
        finish_child(&mut child);
        return DestinationDrivenOutcome {
            stats: DestinationDrivenStats::default(),
            error: Some(error),
        };
    }
    let mut access = RemoteSourceAccess::new(io.reader, io.writer);
    let outcome = run_with_source(destination, options, &mut access);
    let _ = access.send(&Message::Close, Path::new(""));
    drop(access);
    finish_child(&mut child);
    outcome
}

pub(crate) fn run_push_blocking(
    alias: &str,
    user: &Option<String>,
    connect_timeout: Option<u64>,
    remote_root: &Path,
    source: &RootedFs,
    options: DestinationDrivenOptions,
) -> DestinationDrivenOutcome {
    let mut child = match spawn_ssh(alias, user, connect_timeout) {
        Ok(child) => child,
        Err(error) => {
            return DestinationDrivenOutcome {
                stats: DestinationDrivenStats::default(),
                error: Some(error),
            }
        }
    };
    let Some(stdin) = child.stdin.take() else {
        return error_outcome("ssh stdin unavailable");
    };
    let Some(stdout) = child.stdout.take() else {
        return error_outcome("ssh stdout unavailable");
    };
    let mut io = FrameIo {
        reader: stdout,
        writer: stdin,
    };
    if let Err(error) = hello_io(&mut io, DIRECTION_PUSH, remote_root, &options) {
        finish_child(&mut child);
        return DestinationDrivenOutcome {
            stats: DestinationDrivenStats::default(),
            error: Some(error),
        };
    }
    let source = source.clone();
    let responder = std::thread::spawn(move || -> Result<Option<Message>, String> {
        let mut io = io;
        serve_source_loop(&mut io, &source).map_err(|error| error.to_string())
    });
    let joined = responder.join();
    finish_child(&mut child);
    match joined {
        Ok(Ok(Some(Message::Outcome { stats, error }))) => outcome_from_wire(stats, error),
        Ok(Ok(_)) => error_outcome("push agent ended without an outcome"),
        Ok(Err(message)) => error_outcome(message),
        Err(_) => error_outcome("destination slice responder panicked"),
    }
}
