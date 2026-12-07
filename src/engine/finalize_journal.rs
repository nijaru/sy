use super::domain::{
    EntryIdentity, InvalidRelativePath, InvalidTimestamp, RelativePath, Timestamp,
};
use crate::endpoint::transfer::ModeIntent;
use std::ffi::{OsStr, OsString};
use std::io;
use std::ops::Range;
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter, SeekFrom};

const TRAILER_LEN: u64 = 4;
const MAX_RECORD_PAYLOAD: usize = 1024 * 1024;
const FIELD_MODE: u8 = 1 << 0;
const FIELD_MODIFIED: u8 = 1 << 1;
const FIELD_MODE_SOURCE: u8 = 1 << 2;
const FIELD_TIME_SOURCE: u8 = 1 << 3;
const FIELD_MASK: u8 = FIELD_MODE | FIELD_MODIFIED | FIELD_MODE_SOURCE | FIELD_TIME_SOURCE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryTarget {
    Create,
    Observed(EntryIdentity),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeIntent {
    Source,
    Exact(Timestamp),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizeMetadata {
    pub path: RelativePath,
    pub source_path: RelativePath,
    pub source_identity: EntryIdentity,
    pub target: DirectoryTarget,
    pub preserve_source: bool,
    pub unix_mode: Option<ModeIntent>,
    pub modified: Option<TimeIntent>,
}

#[derive(Debug, thiserror::Error)]
pub enum FinalizeJournalError {
    #[error(transparent)]
    Io(#[from] io::Error),

    #[error("finalize journal temporary-file worker failed: {0}")]
    Worker(String),

    #[error("finalize metadata request for {0} has no fields")]
    EmptyMetadata(PathBuf),

    #[error("finalize journal record is too large: {actual} bytes, maximum {maximum}")]
    RecordTooLarge { actual: usize, maximum: usize },

    #[error("invalid finalize journal record: {0}")]
    InvalidRecord(&'static str),

    #[error(transparent)]
    InvalidRelativePath(#[from] InvalidRelativePath),

    #[error(transparent)]
    InvalidTimestamp(#[from] InvalidTimestamp),
}

pub type Result<T> = std::result::Result<T, FinalizeJournalError>;

/// Exact bounded-memory spool for metadata that must run after namespace work.
///
/// Records are appended in deterministic reconciliation order and replayed from
/// the end. Directory finalization therefore runs child-before-parent without
/// retaining an in-memory directory stack or record-offset index.
const RESIDENT_BYTES: usize = 64 * 1024;

enum Storage {
    Memory(Vec<u8>),
    File {
        file: tokio::fs::File,
        bytes: Vec<u8>,
        start: Option<u64>,
    },
}

#[derive(Clone, Copy)]
enum Replay {
    Forward,
    Reverse,
}

impl Storage {
    async fn read_range(
        &mut self,
        range: Range<u64>,
        extent: u64,
        direction: Replay,
    ) -> Result<&[u8]> {
        if range.start >= range.end || range.end > extent {
            return Err(FinalizeJournalError::InvalidRecord(
                "record extends outside journal",
            ));
        }
        match self {
            Self::Memory(bytes) => Ok(&bytes[range.start as usize..range.end as usize]),
            Self::File { file, bytes, start } => {
                let from = if let Some(from) = (*start)
                    .filter(|&from| range.start >= from && range.end - from <= bytes.len() as u64)
                {
                    from
                } else {
                    // Read ahead in replay order. Most records are served from
                    // one bounded window; an oversized record fits on its own.
                    let width = (RESIDENT_BYTES as u64).max(range.end - range.start);
                    let (from, to) = match direction {
                        Replay::Forward => {
                            (range.start, extent.min(range.start.saturating_add(width)))
                        }
                        Replay::Reverse => (range.end.saturating_sub(width), range.end),
                    };
                    // A short read or cancelled refill must not certify any
                    // part of the replacement window as readable.
                    *start = None;
                    file.seek(SeekFrom::Start(from)).await?;
                    let len = (to - from) as usize;
                    if len > bytes.capacity() {
                        bytes.reserve_exact(len - bytes.len());
                    }
                    bytes.resize(len, 0);
                    file.read_exact(bytes).await?;
                    *start = Some(from);
                    from
                };
                Ok(&bytes[(range.start - from) as usize..(range.end - from) as usize])
            }
        }
    }
}

enum Writer {
    Memory(Vec<u8>),
    File(BufWriter<tokio::fs::File>),
}

pub struct FinalizeJournal {
    writer: Writer,
    records: usize,
    end: u64,
    healthy: bool,
}

impl Default for FinalizeJournal {
    fn default() -> Self {
        Self {
            writer: Writer::Memory(Vec::new()),
            records: 0,
            end: 0,
            healthy: true,
        }
    }
}

impl FinalizeJournal {
    pub async fn new() -> Result<Self> {
        Ok(Self::default())
    }

    async fn open_spill() -> Result<BufWriter<tokio::fs::File>> {
        let file = tokio::task::spawn_blocking(tempfile::tempfile)
            .await
            .map_err(|error| FinalizeJournalError::Worker(error.to_string()))??;
        Ok(BufWriter::new(tokio::fs::File::from_std(file)))
    }

    pub async fn append(&mut self, metadata: &FinalizeMetadata) -> Result<()> {
        if !self.healthy {
            return Err(FinalizeJournalError::InvalidRecord(
                "incomplete finalize journal write",
            ));
        }
        if !metadata.preserve_source && metadata.unix_mode.is_none() && metadata.modified.is_none()
        {
            return Err(FinalizeJournalError::EmptyMetadata(
                metadata.path.as_path().to_path_buf(),
            ));
        }

        let payload = encode_metadata(metadata)?;
        if payload.len() > MAX_RECORD_PAYLOAD {
            return Err(FinalizeJournalError::RecordTooLarge {
                actual: payload.len(),
                maximum: MAX_RECORD_PAYLOAD,
            });
        }
        let payload_len =
            u32::try_from(payload.len()).map_err(|_| FinalizeJournalError::RecordTooLarge {
                actual: payload.len(),
                maximum: MAX_RECORD_PAYLOAD,
            })?;

        let end = self
            .end
            .checked_add(u64::from(payload_len) + 2 * TRAILER_LEN)
            .ok_or_else(|| io::Error::other("finalize journal extent overflow"))?;
        let records = self
            .records
            .checked_add(1)
            .ok_or_else(|| io::Error::other("finalize journal record count overflow"))?;

        self.healthy = false;
        if end > RESIDENT_BYTES as u64 {
            if let Writer::Memory(bytes) = &self.writer {
                let mut file = Self::open_spill().await?;
                file.write_all(bytes).await?;
                self.writer = Writer::File(file);
            }
        }
        let len = payload_len.to_be_bytes();
        match &mut self.writer {
            Writer::Memory(bytes) => {
                let end = end as usize;
                if end > bytes.capacity() {
                    let capacity = end.max((bytes.capacity() * 2).min(RESIDENT_BYTES));
                    bytes.reserve_exact(capacity - bytes.len());
                }
                bytes.extend_from_slice(&len);
                bytes.extend_from_slice(&payload);
                bytes.extend_from_slice(&len);
            }
            Writer::File(file) => {
                file.write_all(&len).await?;
                file.write_all(&payload).await?;
                file.write_all(&len).await?;
            }
        }
        self.end = end;
        self.records = records;
        self.healthy = true;
        Ok(())
    }

    pub async fn seal(self) -> Result<FinalizeJournalReader> {
        if !self.healthy {
            return Err(FinalizeJournalError::InvalidRecord(
                "incomplete finalize journal write",
            ));
        }
        let (storage, length) = match self.writer {
            Writer::Memory(bytes) => {
                let length = bytes.len() as u64;
                (Storage::Memory(bytes), length)
            }
            Writer::File(mut file) => {
                file.flush().await?;
                let file = file.into_inner();
                let length = file.metadata().await?.len();
                (
                    Storage::File {
                        file,
                        bytes: Vec::new(),
                        start: None,
                    },
                    length,
                )
            }
        };
        if length != self.end {
            return Err(FinalizeJournalError::InvalidRecord(
                "finalize journal extent changed",
            ));
        }
        Ok(FinalizeJournalReader {
            storage,
            extent: self.end,
            cursor: self.end,
            remaining: self.records,
            forward_cursor: 0,
        })
    }
}

pub struct FinalizeJournalReader {
    storage: Storage,
    extent: u64,
    cursor: u64,
    remaining: usize,
    forward_cursor: u64,
}

impl FinalizeJournalReader {
    #[cfg(test)]
    pub(crate) async fn validate_records<F, Fut, E>(
        &mut self,
        mut validate: F,
    ) -> std::result::Result<(), E>
    where
        F: FnMut(FinalizeMetadata) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<(), E>>,
        E: From<FinalizeJournalError>,
    {
        let saved = (self.cursor, self.remaining, self.forward_cursor);
        while let Some(record) = self.next().await? {
            validate(record).await?;
        }
        (self.cursor, self.remaining, self.forward_cursor) = saved;
        Ok(())
    }

    /// Consume preparation requests in the same order as the semantic plan.
    pub async fn next_forward(&mut self) -> Result<Option<FinalizeMetadata>> {
        if self.remaining == 0 {
            if self.forward_cursor != self.extent {
                return Err(FinalizeJournalError::InvalidRecord(
                    "trailing bytes after final record",
                ));
            }
            return Ok(None);
        }
        let header = self.forward_cursor;
        let len = self.record_length_at(header, Replay::Forward).await?;
        let end = header.checked_add(len + 2 * TRAILER_LEN).ok_or(
            FinalizeJournalError::InvalidRecord("record length overflow"),
        )?;
        let record = self.read_record(header..end, len, Replay::Forward).await?;
        self.forward_cursor = end;
        self.remaining -= 1;
        Ok(Some(record))
    }

    pub async fn next(&mut self) -> Result<Option<FinalizeMetadata>> {
        if self.cursor == 0 {
            if self.remaining != 0 {
                return Err(FinalizeJournalError::InvalidRecord(
                    "journal ended before all records were decoded",
                ));
            }
            return Ok(None);
        }
        if self.remaining == 0 {
            return Err(FinalizeJournalError::InvalidRecord(
                "trailing bytes after final record",
            ));
        }
        if self.cursor < TRAILER_LEN {
            return Err(FinalizeJournalError::InvalidRecord(
                "truncated record trailer",
            ));
        }

        let trailer = self.cursor - TRAILER_LEN;
        let len = self.record_length_at(trailer, Replay::Reverse).await?;
        let header =
            trailer
                .checked_sub(len + TRAILER_LEN)
                .ok_or(FinalizeJournalError::InvalidRecord(
                    "record extends before journal start",
                ))?;
        let record = self
            .read_record(header..self.cursor, len, Replay::Reverse)
            .await?;
        self.cursor = header;
        self.remaining -= 1;
        Ok(Some(record))
    }

    async fn record_length_at(&mut self, offset: u64, direction: Replay) -> Result<u64> {
        let end = offset
            .checked_add(TRAILER_LEN)
            .ok_or(FinalizeJournalError::InvalidRecord(
                "record length overflow",
            ))?;
        let bytes = self
            .storage
            .read_range(offset..end, self.extent, direction)
            .await?;
        let len = u32::from_be_bytes(bytes.try_into().expect("record length width")) as usize;
        if len == 0 {
            return Err(FinalizeJournalError::InvalidRecord("empty record"));
        }
        if len > MAX_RECORD_PAYLOAD {
            return Err(FinalizeJournalError::RecordTooLarge {
                actual: len,
                maximum: MAX_RECORD_PAYLOAD,
            });
        }
        Ok(len as u64)
    }

    async fn read_record(
        &mut self,
        range: Range<u64>,
        len: u64,
        direction: Replay,
    ) -> Result<FinalizeMetadata> {
        let bytes = self
            .storage
            .read_range(range, self.extent, direction)
            .await?;
        let (header, rest) = bytes.split_at(TRAILER_LEN as usize);
        let (payload, trailer) = rest.split_at(len as usize);
        let expected = (len as u32).to_be_bytes();
        if header != expected || trailer != expected {
            return Err(FinalizeJournalError::InvalidRecord(
                "mismatched record lengths",
            ));
        }
        decode_metadata(payload)
    }
}

fn encode_metadata(metadata: &FinalizeMetadata) -> Result<Vec<u8>> {
    let mut payload = Vec::new();
    encode_path(&mut payload, metadata.path.as_path().as_os_str())?;
    encode_path(&mut payload, metadata.source_path.as_path().as_os_str())?;
    validate_intent(
        metadata.preserve_source,
        metadata.unix_mode,
        metadata.modified,
    )?;

    let mut fields = 0_u8;
    if metadata.unix_mode.is_some() {
        fields |= FIELD_MODE;
    }
    if metadata.modified.is_some() {
        fields |= FIELD_MODIFIED;
    }
    if metadata.unix_mode == Some(ModeIntent::Source) {
        fields |= FIELD_MODE_SOURCE;
    }
    if metadata.modified == Some(TimeIntent::Source) {
        fields |= FIELD_TIME_SOURCE;
    }
    payload.push(fields);
    payload.extend_from_slice(metadata.source_identity.as_bytes());
    match metadata.target {
        DirectoryTarget::Create => payload.push(0),
        DirectoryTarget::Observed(identity) => {
            payload.push(1);
            payload.extend_from_slice(identity.as_bytes());
        }
    }
    payload.push(u8::from(metadata.preserve_source));

    if let Some(ModeIntent::Exact(mode)) = metadata.unix_mode {
        payload.extend_from_slice(&mode.to_be_bytes());
    }
    if let Some(TimeIntent::Exact(modified)) = metadata.modified {
        payload.extend_from_slice(&modified.seconds().to_be_bytes());
        payload.extend_from_slice(&modified.nanoseconds().to_be_bytes());
    }
    Ok(payload)
}

fn decode_metadata(payload: &[u8]) -> Result<FinalizeMetadata> {
    let mut reader = SliceReader::new(payload);
    let path = RelativePath::new(decode_path(&mut reader)?)?;
    let source_path = RelativePath::new(decode_path(&mut reader)?)?;
    let fields = reader.u8()?;
    if fields & !FIELD_MASK != 0
        || (fields & FIELD_MODE_SOURCE != 0 && fields & FIELD_MODE == 0)
        || (fields & FIELD_TIME_SOURCE != 0 && fields & FIELD_MODIFIED == 0)
    {
        return Err(FinalizeJournalError::InvalidRecord(
            "unknown metadata field bits",
        ));
    }

    let source_identity = EntryIdentity::from_bytes(
        reader
            .take(32)?
            .try_into()
            .map_err(|_| FinalizeJournalError::InvalidRecord("identity length"))?,
    );
    let target = match reader.u8()? {
        0 => DirectoryTarget::Create,
        1 => DirectoryTarget::Observed(EntryIdentity::from_bytes(
            reader
                .take(32)?
                .try_into()
                .map_err(|_| FinalizeJournalError::InvalidRecord("identity length"))?,
        )),
        _ => {
            return Err(FinalizeJournalError::InvalidRecord(
                "unknown directory target",
            ))
        }
    };
    let preserve_source = match reader.u8()? {
        0 => false,
        1 => true,
        _ => {
            return Err(FinalizeJournalError::InvalidRecord(
                "invalid preservation policy",
            ))
        }
    };
    let unix_mode = if fields & FIELD_MODE != 0 {
        Some(if fields & FIELD_MODE_SOURCE != 0 {
            ModeIntent::Source
        } else {
            ModeIntent::Exact(reader.u32()?)
        })
    } else {
        None
    };
    let modified = if fields & FIELD_MODIFIED != 0 {
        Some(if fields & FIELD_TIME_SOURCE != 0 {
            TimeIntent::Source
        } else {
            TimeIntent::Exact(Timestamp::new(reader.i64()?, reader.u32()?)?)
        })
    } else {
        None
    };
    reader.finish()?;
    validate_intent(preserve_source, unix_mode, modified)?;

    Ok(FinalizeMetadata {
        path,
        source_path,
        source_identity,
        target,
        preserve_source,
        unix_mode,
        modified,
    })
}

fn validate_intent(
    preserve_source: bool,
    mode: Option<ModeIntent>,
    time: Option<TimeIntent>,
) -> Result<()> {
    if (!preserve_source && (mode == Some(ModeIntent::Source) || time == Some(TimeIntent::Source)))
        || matches!(mode, Some(ModeIntent::Exact(value)) if value & !0o7777 != 0)
    {
        return Err(FinalizeJournalError::InvalidRecord(
            "invalid directory metadata intent",
        ));
    }
    Ok(())
}

fn encode_path(payload: &mut Vec<u8>, path: &OsStr) -> Result<()> {
    let bytes = encode_native_path(path);
    let len = u32::try_from(bytes.len()).map_err(|_| FinalizeJournalError::RecordTooLarge {
        actual: bytes.len(),
        maximum: MAX_RECORD_PAYLOAD,
    })?;
    payload.extend_from_slice(&len.to_be_bytes());
    payload.extend_from_slice(&bytes);
    Ok(())
}

fn decode_path(reader: &mut SliceReader<'_>) -> Result<PathBuf> {
    let len = reader.u32()? as usize;
    decode_native_path(reader.take(len)?)
}

#[cfg(unix)]
fn encode_native_path(path: &OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_bytes().to_vec()
}

#[cfg(unix)]
fn decode_native_path(path: &[u8]) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Ok(PathBuf::from(OsString::from_vec(path.to_vec())))
}

#[cfg(windows)]
fn encode_native_path(path: &OsStr) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    let mut bytes = Vec::new();
    for unit in path.encode_wide() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

#[cfg(windows)]
fn decode_native_path(path: &[u8]) -> Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    if path.len() % 2 != 0 {
        return Err(FinalizeJournalError::InvalidRecord(
            "odd byte length in Windows finalize journal path",
        ));
    }
    let wide = path
        .chunks_exact(2)
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect::<Vec<_>>();
    Ok(PathBuf::from(OsString::from_wide(&wide)))
}

#[cfg(not(any(unix, windows)))]
fn encode_native_path(path: &OsStr) -> Vec<u8> {
    path.to_string_lossy().into_owned().into_bytes()
}

#[cfg(not(any(unix, windows)))]
fn decode_native_path(path: &[u8]) -> Result<PathBuf> {
    let value = String::from_utf8(path.to_vec()).map_err(|_| {
        FinalizeJournalError::InvalidRecord(
            "non-Unicode path in finalize journal on unsupported platform",
        )
    })?;
    Ok(PathBuf::from(value))
}

struct SliceReader<'a> {
    payload: &'a [u8],
    offset: usize,
}

impl<'a> SliceReader<'a> {
    const fn new(payload: &'a [u8]) -> Self {
        Self { payload, offset: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(len)
            .ok_or(FinalizeJournalError::InvalidRecord(
                "record length overflow",
            ))?;
        let value = self
            .payload
            .get(self.offset..end)
            .ok_or(FinalizeJournalError::InvalidRecord("truncated record"))?;
        self.offset = end;
        Ok(value)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let bytes = self.take(N)?;
        let mut value = [0_u8; N];
        value.copy_from_slice(bytes);
        Ok(value)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.array::<4>()?))
    }

    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_be_bytes(self.array::<8>()?))
    }

    fn finish(self) -> Result<()> {
        if self.offset != self.payload.len() {
            return Err(FinalizeJournalError::InvalidRecord(
                "trailing bytes in record",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(value: &str) -> RelativePath {
        RelativePath::new(PathBuf::from(value)).unwrap()
    }

    #[tokio::test]
    async fn replays_child_before_parent() {
        let mut journal = FinalizeJournal::new().await.unwrap();
        let parent = FinalizeMetadata {
            path: path("parent"),
            source_path: path("parent"),
            source_identity: EntryIdentity::from_bytes([1; 32]),
            target: DirectoryTarget::Observed(EntryIdentity::from_bytes([2; 32])),
            preserve_source: true,
            unix_mode: Some(crate::endpoint::transfer::ModeIntent::Exact(0o755)),
            modified: Some(crate::engine::finalize_journal::TimeIntent::Exact(
                Timestamp::UNIX_EPOCH,
            )),
        };
        let child = FinalizeMetadata {
            path: path("parent/child"),
            source_path: path("parent/child"),
            source_identity: EntryIdentity::from_bytes([3; 32]),
            target: DirectoryTarget::Create,
            preserve_source: true,
            unix_mode: Some(crate::endpoint::transfer::ModeIntent::Exact(0o700)),
            modified: None,
        };
        journal.append(&parent).await.unwrap();
        journal.append(&child).await.unwrap();

        let mut reader = journal.seal().await.unwrap();
        assert_eq!(reader.next().await.unwrap(), Some(child));
        assert_eq!(reader.next().await.unwrap(), Some(parent));
        assert_eq!(reader.next().await.unwrap(), None);
    }

    #[tokio::test]
    async fn mapped_source_intents_and_retained_destination_values_round_trip_without_scan_scalars()
    {
        for (mode, time) in [
            (ModeIntent::Source, TimeIntent::Source),
            (
                ModeIntent::Exact(0o500),
                TimeIntent::Exact(Timestamp::new(-1, 999999999).unwrap()),
            ),
        ] {
            let record = FinalizeMetadata {
                path: path("target/dir"),
                source_path: path("input/dir"),
                source_identity: EntryIdentity::from_bytes([7; 32]),
                target: DirectoryTarget::Observed(EntryIdentity::from_bytes([9; 32])),
                preserve_source: true,
                unix_mode: Some(mode),
                modified: Some(time),
            };
            let mut journal = FinalizeJournal::new().await.unwrap();
            journal.append(&record).await.unwrap();
            let mut reader = journal.seal().await.unwrap();
            assert_eq!(reader.next().await.unwrap(), Some(record.clone()));
            assert!(reader.next().await.unwrap().is_none());
            let mut invalid = record;
            invalid.preserve_source = false;
            if mode == ModeIntent::Source {
                assert!(matches!(
                    encode_metadata(&invalid),
                    Err(FinalizeJournalError::InvalidRecord(_))
                ));
            } else {
                assert_eq!(
                    decode_metadata(&encode_metadata(&invalid).unwrap()).unwrap(),
                    invalid
                );
            }
        }
    }

    #[tokio::test]
    async fn rejects_empty_metadata_request() {
        let mut journal = FinalizeJournal::new().await.unwrap();
        let metadata = FinalizeMetadata {
            path: path("directory"),
            source_path: path("directory"),
            source_identity: EntryIdentity::from_bytes([1; 32]),
            target: DirectoryTarget::Create,
            preserve_source: false,
            unix_mode: None,
            modified: None,
        };
        assert!(matches!(
            journal.append(&metadata).await.unwrap_err(),
            FinalizeJournalError::EmptyMetadata(_)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preserves_non_utf8_paths() {
        use std::os::unix::ffi::OsStringExt;

        let path =
            RelativePath::new(PathBuf::from(OsString::from_vec(vec![b'd', 0x80, b'r']))).unwrap();
        let metadata = FinalizeMetadata {
            source_path: path.clone(),
            path,
            source_identity: EntryIdentity::from_bytes([1; 32]),
            target: DirectoryTarget::Create,
            preserve_source: true,
            unix_mode: None,
            modified: Some(crate::engine::finalize_journal::TimeIntent::Exact(
                Timestamp::UNIX_EPOCH,
            )),
        };
        let mut journal = FinalizeJournal::new().await.unwrap();
        journal.append(&metadata).await.unwrap();
        let mut reader = journal.seal().await.unwrap();
        assert_eq!(reader.next().await.unwrap(), Some(metadata));
    }

    #[tokio::test]
    async fn spill_preserves_forward_and_reverse_order() {
        let mut journal = FinalizeJournal::default();
        let mut records = Vec::new();
        while matches!(journal.writer, Writer::Memory(_)) {
            let metadata = FinalizeMetadata {
                path: path(&format!("directory-{}", records.len())),
                source_path: path("source"),
                source_identity: EntryIdentity::from_bytes([1; 32]),
                target: DirectoryTarget::Create,
                preserve_source: true,
                unix_mode: None,
                modified: None,
            };
            journal.append(&metadata).await.unwrap();
            records.push(metadata);
            assert!(records.len() <= RESIDENT_BYTES / (2 * TRAILER_LEN as usize));
        }
        let mut wide = records[0].clone();
        wide.path = path(&format!("{}large", "segment/".repeat(9_000)));
        journal.append(&wide).await.unwrap();
        records.push(wide);
        let mut tail = records[0].clone();
        tail.path = path("after-large-record");
        journal.append(&tail).await.unwrap();
        records.push(tail);

        let mut reader = journal.seal().await.unwrap();
        let mut reverse = records.iter().rev();
        reader
            .validate_records(|record| {
                assert_eq!(Some(&record), reverse.next());
                std::future::ready(Ok::<_, FinalizeJournalError>(()))
            })
            .await
            .unwrap();
        assert!(reverse.next().is_none());
        for record in records {
            assert_eq!(reader.next_forward().await.unwrap(), Some(record));
        }
        assert!(reader.next_forward().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn failed_refill_never_caches_partial_bytes() {
        let file = tokio::fs::File::from_std(tempfile::tempfile().unwrap());
        let mut storage = Storage::File {
            file,
            bytes: Vec::new(),
            start: None,
        };
        let extent = (2 * RESIDENT_BYTES) as u64;
        let Storage::File { file, .. } = &mut storage else {
            unreachable!()
        };
        file.set_len(extent).await.unwrap();
        assert_eq!(
            storage
                .read_range(0..4, extent, Replay::Forward)
                .await
                .unwrap(),
            [0; 4]
        );
        let Storage::File { file, .. } = &mut storage else {
            unreachable!()
        };
        file.set_len(RESIDENT_BYTES as u64 + 2).await.unwrap();
        for _ in 0..2 {
            assert!(storage
                .read_range(
                    RESIDENT_BYTES as u64..RESIDENT_BYTES as u64 + 4,
                    extent,
                    Replay::Forward
                )
                .await
                .is_err());
        }
    }

    #[tokio::test]
    async fn rejects_corrupt_trailing_length() {
        let mut journal = FinalizeJournal::new().await.unwrap();
        journal
            .append(&FinalizeMetadata {
                path: path("directory"),
                source_path: path("directory"),
                source_identity: EntryIdentity::from_bytes([1; 32]),
                target: DirectoryTarget::Create,
                preserve_source: true,
                unix_mode: Some(crate::endpoint::transfer::ModeIntent::Exact(0o755)),
                modified: None,
            })
            .await
            .unwrap();
        let mut reader = journal.seal().await.unwrap();
        let end = reader.cursor as usize;
        let Storage::Memory(bytes) = &mut reader.storage else {
            panic!("one record should be resident");
        };
        bytes[end - TRAILER_LEN as usize..end].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(matches!(
            reader.next().await.unwrap_err(),
            FinalizeJournalError::RecordTooLarge { .. }
        ));
    }
}
