//! Completed discovery in a bounded buffer, spilling to a private file when full.
//!
//! Local and remote producers share this format. Checksums detect damaged
//! records; scratch is not an authenticated historical filesystem catalogue.
use super::domain::{Entry, EntryIdentity, EntryKind, RelativePath, Timestamp};
use super::native_path;
use super::reconcile::{BoxError, EntryStream};
use crate::engine::scan::SpecialFile;
use crate::protocol::SpecialKind;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader, BufWriter};

const BUFFER_BYTES: usize = 64 * 1024;
const RESIDENT_BYTES: usize = 256 * 1024;
const MAX_PATH_BYTES: usize = 128 * 1024;
pub(super) const MAX_RECORD_BYTES: usize = 2 * MAX_PATH_BYTES + 256;
const HEADER_BYTES: u64 = 4 + 32;
const SPECIAL_RECORD: u32 = 1 << 31;

#[cfg(test)]
mod tests;

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[derive(Serialize, Deserialize)]
enum Kind {
    File,
    Directory,
    Symlink,
}

#[derive(Serialize, Deserialize)]
enum Identity {
    None,
    Endpoint([u8; 32]),
    Protected,
}

// Borrowed slices keep a malicious/corrupt length from allocating a collection.
// These records are process-private, not an application wire schema.
#[derive(Serialize, Deserialize)]
struct Record<'a> {
    #[serde(borrow)]
    path: &'a [u8],
    kind: Kind,
    size: u64,
    seconds: i64,
    nanoseconds: u32,
    mode: Option<u32>,
    target: Option<&'a [u8]>,
    identity: Identity,
    hardlink_group: Option<[u8; 32]>,
}

fn check_path(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_PATH_BYTES {
        return Err(invalid("discovery path exceeds record limit"));
    }
    #[cfg(unix)]
    let nul = bytes.contains(&0);
    #[cfg(windows)]
    let nul = {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str().encode_wide().any(|unit| unit == 0)
    };
    #[cfg(not(any(unix, windows)))]
    let nul = bytes.contains(&0);
    let _ = path;
    if nul {
        return Err(invalid("discovery path contains NUL"));
    }
    Ok(())
}

pub(super) fn encode(entry: &Entry) -> io::Result<Vec<u8>> {
    let path = native_path::encode(entry.path.as_path().as_os_str());
    check_path(entry.path.as_path(), &path)?;
    let target = entry
        .symlink_target
        .as_deref()
        .map(|target| {
            let bytes = native_path::encode(target.as_os_str());
            check_path(target, &bytes)?;
            Ok::<_, io::Error>(bytes)
        })
        .transpose()?;
    postcard::to_allocvec(&Record {
        path: &path,
        kind: match entry.kind {
            EntryKind::File => Kind::File,
            EntryKind::Directory => Kind::Directory,
            EntryKind::Symlink => Kind::Symlink,
        },
        size: entry.size,
        seconds: entry.modified.seconds(),
        nanoseconds: entry.modified.nanoseconds(),
        mode: entry.unix_mode,
        target: target.as_deref(),
        identity: if entry.is_protected() {
            Identity::Protected
        } else {
            entry.identity.map_or(Identity::None, |value| {
                Identity::Endpoint(*value.as_bytes())
            })
        },
        hardlink_group: entry.hardlink_group.map(|value| *value.as_bytes()),
    })
    .map_err(|_| invalid("cannot encode discovery record"))
}

pub(super) fn decode(payload: &[u8]) -> io::Result<Entry> {
    let (record, remaining) = postcard::take_from_bytes::<Record<'_>>(payload)
        .map_err(|_| invalid("invalid discovery record"))?;
    if !remaining.is_empty() {
        return Err(invalid("trailing discovery record bytes"));
    }
    // Bound before constructing owned native paths.
    if record.path.len() > MAX_PATH_BYTES
        || record
            .target
            .is_some_and(|target| target.len() > MAX_PATH_BYTES)
    {
        return Err(invalid("discovery path exceeds record limit"));
    }
    let path = native_path::decode(record.path)?;
    check_path(&path, record.path)?;
    let path = RelativePath::new(path).map_err(|_| invalid("invalid discovery relative path"))?;
    let target = record
        .target
        .map(|bytes| {
            let path = native_path::decode(bytes)?;
            check_path(&path, bytes)?;
            Ok::<_, io::Error>(path)
        })
        .transpose()?;
    let kind = match record.kind {
        Kind::File => EntryKind::File,
        Kind::Directory => EntryKind::Directory,
        Kind::Symlink => EntryKind::Symlink,
    };
    let identity = match record.identity {
        Identity::None => None,
        Identity::Endpoint(bytes) => Some(EntryIdentity::from_bytes(bytes)),
        Identity::Protected => return Ok(Entry::protected(path, kind)),
    };
    Ok(Entry {
        path,
        kind,
        size: record.size,
        modified: Timestamp::new(record.seconds, record.nanoseconds)
            .map_err(|_| invalid("invalid discovery timestamp"))?,
        unix_mode: record.mode,
        symlink_target: target,
        identity,
        hardlink_group: record.hardlink_group.map(EntryIdentity::from_bytes),
    })
}

fn checksum(ordinal: u64, envelope: u32, payload: &[u8]) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"sy/discovery/v1\0");
    hasher.update(&ordinal.to_le_bytes());
    hasher.update(&envelope.to_be_bytes());
    hasher.update(payload);
    hasher.finalize()
}

enum CaptureStorage {
    Memory(Vec<u8>),
    File(BufWriter<tokio::fs::File>),
}

pub(crate) struct EntryCapture {
    storage: CaptureStorage,
    previous: Option<RelativePath>,
    records: u64,
    end: u64,
    healthy: bool,
}

enum ReplayStorage {
    Memory(std::io::Cursor<Vec<u8>>),
    File(BufReader<tokio::fs::File>),
}

impl ReplayStorage {
    fn reader(&mut self) -> &mut (dyn tokio::io::AsyncRead + Send + Unpin) {
        match self {
            Self::Memory(bytes) => bytes,
            Self::File(file) => file,
        }
    }

    async fn len(&self) -> io::Result<u64> {
        match self {
            Self::Memory(bytes) => Ok(bytes.get_ref().len() as u64),
            Self::File(file) => Ok(file.get_ref().metadata().await?.len()),
        }
    }
}

struct Replay {
    storage: ReplayStorage,
    records: u64,
    end: u64,
    ordinal: u64,
    offset: u64,
    healthy: bool,
}

impl EntryCapture {
    pub(crate) fn new() -> Self {
        Self {
            storage: CaptureStorage::Memory(Vec::new()),
            previous: None,
            records: 0,
            end: 0,
            healthy: true,
        }
    }

    async fn spill(&mut self) -> io::Result<()> {
        if let CaptureStorage::Memory(bytes) = &self.storage {
            let file = tokio::task::spawn_blocking(tempfile::tempfile)
                .await
                .map_err(io::Error::other)??;
            let mut file = BufWriter::with_capacity(BUFFER_BYTES, tokio::fs::File::from_std(file));
            file.write_all(bytes).await?;
            self.storage = CaptureStorage::File(file);
        }
        Ok(())
    }

    pub(crate) async fn append(&mut self, entry: &Entry) -> io::Result<()> {
        self.append_record(&entry.path, false, || encode(entry))
            .await
    }

    pub(crate) async fn append_special(&mut self, entry: &SpecialFile) -> io::Result<()> {
        self.append_record(&entry.path, true, || {
            let path = native_path::encode(entry.path.as_path().as_os_str());
            check_path(entry.path.as_path(), &path)?;
            postcard::to_allocvec(&(path.as_slice(), entry.kind))
                .map_err(|_| invalid("cannot encode special discovery record"))
        })
        .await
    }

    async fn append_record(
        &mut self,
        path: &RelativePath,
        special: bool,
        encode: impl FnOnce() -> io::Result<Vec<u8>>,
    ) -> io::Result<()> {
        if !self.healthy {
            return Err(invalid("discovery capture is terminal"));
        }
        // Validation, partial writes and cancellation all make failure terminal.
        self.healthy = false;
        if self
            .previous
            .as_ref()
            .is_some_and(|previous| path <= previous)
        {
            return Err(invalid("discovery entries are not strictly ordered"));
        }
        let payload = encode()?;
        if payload.len() > MAX_RECORD_BYTES {
            return Err(invalid("discovery record exceeds limit"));
        }
        let length = u32::try_from(payload.len())
            .map_err(|_| invalid("discovery record exceeds length range"))?;
        let end = self
            .end
            .checked_add(HEADER_BYTES + u64::from(length))
            .ok_or_else(|| invalid("discovery extent overflow"))?;
        let records = self
            .records
            .checked_add(1)
            .ok_or_else(|| invalid("discovery count overflow"))?;
        if end > RESIDENT_BYTES as u64 {
            self.spill().await?;
        }
        let envelope = length | if special { SPECIAL_RECORD } else { 0 };
        let tag = checksum(self.records, envelope, &payload);
        match &mut self.storage {
            CaptureStorage::Memory(bytes) => {
                let end = end as usize; // The bounded in-memory extent fits usize.
                if end > bytes.capacity() {
                    let capacity = end.max((bytes.capacity() * 2).min(RESIDENT_BYTES));
                    bytes.reserve_exact(capacity - bytes.len());
                }
                bytes.extend_from_slice(&envelope.to_be_bytes());
                bytes.extend_from_slice(tag.as_bytes());
                bytes.extend_from_slice(&payload);
            }
            CaptureStorage::File(file) => {
                file.write_u32(envelope).await?;
                file.write_all(tag.as_bytes()).await?;
                file.write_all(&payload).await?;
            }
        }
        self.end = end;
        self.records = records;
        self.previous = Some(path.clone());
        self.healthy = true;
        Ok(())
    }

    async fn replay(self) -> io::Result<Replay> {
        if !self.healthy {
            return Err(invalid("discovery capture is terminal"));
        }
        let storage = match self.storage {
            CaptureStorage::Memory(bytes) => ReplayStorage::Memory(std::io::Cursor::new(bytes)),
            CaptureStorage::File(mut file) => {
                file.flush().await?;
                let mut file = file.into_inner();
                file.seek(io::SeekFrom::Start(0)).await?;
                ReplayStorage::File(BufReader::with_capacity(BUFFER_BYTES, file))
            }
        };
        if storage.len().await? != self.end {
            return Err(invalid("discovery capture extent mismatch"));
        }
        Ok(Replay {
            storage,
            records: self.records,
            end: self.end,
            ordinal: 0,
            offset: 0,
            healthy: true,
        })
    }

    pub(crate) async fn seal(self) -> io::Result<EntryStream> {
        let replay = self.replay().await?;
        let entries = futures::stream::try_unfold(replay, |mut replay| async move {
            Ok::<_, io::Error>(replay.next_record().await?.map(|entry| (entry, replay)))
        })
        .map(|result| {
            result
                .map_err(|error| Box::new(error) as BoxError)
                .and_then(|entry| entry)
        });
        Ok(EntryStream::captured(entries))
    }
}

impl Replay {
    #[cfg(test)]
    async fn next(&mut self) -> io::Result<Option<Entry>> {
        self.next_record()
            .await?
            .map(|item| item.map_err(io::Error::other))
            .transpose()
    }

    async fn next_record(&mut self) -> io::Result<Option<Result<Entry, BoxError>>> {
        if !self.healthy {
            return Err(invalid("discovery replay is terminal"));
        }
        self.healthy = false;
        if self.ordinal == self.records {
            if self.offset != self.end || self.storage.len().await? != self.end {
                return Err(invalid("discovery replay extent mismatch"));
            }
            self.healthy = true;
            return Ok(None);
        }
        let reader = self.storage.reader();
        let envelope = reader.read_u32().await?;
        let length = envelope & !SPECIAL_RECORD;
        if length == 0 || u64::from(length) > MAX_RECORD_BYTES as u64 {
            return Err(invalid("invalid discovery record length"));
        }
        let end = self
            .offset
            .checked_add(HEADER_BYTES + u64::from(length))
            .filter(|end| *end <= self.end)
            .ok_or_else(|| invalid("discovery record exceeds extent"))?;
        let mut tag = [0; 32];
        reader.read_exact(&mut tag).await?;
        let mut payload = vec![
            0;
            usize::try_from(length)
                .map_err(|_| invalid("discovery record exceeds target range"))?
        ];
        reader.read_exact(&mut payload).await?;
        if checksum(self.ordinal, envelope, &payload) != blake3::Hash::from(tag) {
            return Err(invalid("damaged discovery record"));
        }
        let entry = if envelope & SPECIAL_RECORD != 0 {
            let (record, remaining) = postcard::take_from_bytes::<(&[u8], SpecialKind)>(&payload)
                .map_err(|_| invalid("invalid special discovery record"))?;
            if !remaining.is_empty() || record.0.len() > MAX_PATH_BYTES {
                return Err(invalid("invalid special discovery path bounds"));
            }
            let path = native_path::decode(record.0)?;
            check_path(&path, record.0)?;
            let path =
                RelativePath::new(path).map_err(|_| invalid("invalid special discovery path"))?;
            Err(Box::new(SpecialFile {
                path,
                kind: record.1,
            }) as BoxError)
        } else {
            Ok(decode(&payload)?)
        };
        self.offset = end;
        self.ordinal += 1;
        self.healthy = true;
        Ok(Some(entry))
    }
}
