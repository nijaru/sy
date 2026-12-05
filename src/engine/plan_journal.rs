use super::domain::{
    ContentComparison, Entry, EntryIdentity, EntryKind, InvalidRelativePath, InvalidTimestamp,
    RelativePath, SkipReason, SyncOp, Timestamp,
};
use crate::resource::ProcessProfile;
use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use tokio::io::{AsyncWriteExt, BufWriter};

mod reader;
pub use reader::PlanJournalReader;
pub(crate) use reader::{PlanRecord, PlanRecordPosition};

pub(crate) const MAX_RECORD_PAYLOAD: usize = 1024 * 1024;
const ENTRY_OPTION_MODE: u8 = 1 << 0;
const ENTRY_OPTION_SYMLINK_TARGET: u8 = 1 << 1;
const ENTRY_OPTION_IDENTITY: u8 = 1 << 2;
const ENTRY_OPTION_HARDLINK_GROUP: u8 = 1 << 3;
const ENTRY_OPTION_MASK: u8 = ENTRY_OPTION_MODE
    | ENTRY_OPTION_SYMLINK_TARGET
    | ENTRY_OPTION_IDENTITY
    | ENTRY_OPTION_HARDLINK_GROUP;

#[derive(Debug, thiserror::Error)]
pub enum PlanJournalError {
    #[error(transparent)]
    Io(#[from] io::Error),

    #[error("plan journal temporary-file worker failed: {0}")]
    Worker(String),

    #[error("plan journal record is empty")]
    EmptyRecord,

    #[error("plan journal record is too large: {actual} bytes, maximum {maximum}")]
    RecordTooLarge { actual: usize, maximum: usize },

    #[error("invalid plan journal record: {0}")]
    InvalidRecord(&'static str),

    #[error(transparent)]
    InvalidRelativePath(#[from] InvalidRelativePath),

    #[error(transparent)]
    InvalidTimestamp(#[from] InvalidTimestamp),
}

pub type Result<T> = std::result::Result<T, PlanJournalError>;

const NORMAL_PLAN_BYTES: usize = 2 * 1024 * 1024;
const CONSTRAINED_JOURNAL_BYTES: usize = 256 * 1024;
const DIRECTORY_BYTES: usize = 16 * 1024;
const PLAN_WRITE_BYTES: usize = 16 * 1024;
const DIRECTORY_WRITE_BYTES: usize = 8 * 1024;
const CHUNK_BYTES: usize = 64 * 1024;
const CONSTRAINED_PLAN_BYTES: usize = CONSTRAINED_JOURNAL_BYTES
    - DIRECTORY_BYTES
    - 2 * (PLAN_WRITE_BYTES + DIRECTORY_WRITE_BYTES)
    - CHUNK_BYTES;

const _: () = {
    assert!(CONSTRAINED_PLAN_BYTES + 2 * CHUNK_BYTES <= CONSTRAINED_JOURNAL_BYTES);
    assert!(DIRECTORY_BYTES + 2 * CHUNK_BYTES <= CONSTRAINED_JOURNAL_BYTES);
};

// The constrained journal uses at most 256 KiB of ordinary scratch capacity:
// 128 KiB plan + 16 KiB preparation + 2 * (16 + 8) KiB buffered writes
// (including Tokio's file buffers) + 64 KiB encoding scratch. Replay has
// one shared 64 KiB chunk and one record workspace, which also fits this
// budget: replay needs a chunk only when at least one stream has spilled.
// A legal larger record can temporarily expand the record workspace up to
// MAX_RECORD_PAYLOAD. The same allowances apply to the 2 MiB normal plan.

/// Bounded spool for semantic planner output. The main and directory-prep
/// streams are both sealed before execution can observe any record.
pub struct PlanJournal {
    plan: PlanSpool,
    directory_prep: PlanSpool,
    payload: Payload,
    saw_create: bool,
    healthy: bool,
}

struct PlanSpool {
    storage: PlanWriter,
    resident_limit: usize,
    write_bytes: usize,
    records: u64,
    end: u64,
}

enum PlanWriter {
    Memory(Vec<u8>),
    Disk(BufWriter<tokio::fs::File>),
}

impl PlanJournal {
    pub async fn new() -> Result<Self> {
        let mut journal = Self::buffered();
        journal.plan.spill().await?;
        Ok(journal)
    }

    pub(super) fn buffered() -> Self {
        Self::for_profile(ProcessProfile::current())
    }

    fn for_profile(profile: ProcessProfile) -> Self {
        let resident_limit = match profile {
            ProcessProfile::Normal => NORMAL_PLAN_BYTES,
            ProcessProfile::Constrained => CONSTRAINED_PLAN_BYTES,
        };
        Self {
            plan: PlanSpool::new(resident_limit, PLAN_WRITE_BYTES),
            directory_prep: PlanSpool::new(DIRECTORY_BYTES, DIRECTORY_WRITE_BYTES),
            payload: Payload::default(),
            saw_create: false,
            healthy: true,
        }
    }

    fn ensure_healthy(&self) -> Result<()> {
        if self.healthy {
            Ok(())
        } else {
            Err(PlanJournalError::InvalidRecord(
                "incomplete plan journal write",
            ))
        }
    }

    pub(crate) async fn append(&mut self, operation: &SyncOp) -> Result<PlanRecordPosition> {
        self.ensure_healthy()?;
        // Missing, failed or cancelled appends must never become a complete plan.
        self.healthy = false;
        self.payload.clear();
        encode_operation_into(operation, &mut self.payload)?;
        let payload = self.payload.as_slice()?;
        let position = self.plan.append(payload).await?;
        let create = matches!(operation, SyncOp::Create { .. });
        // Include the first create even if it is a leaf. Root acquisition must
        // happen at its original place among the directory actions.
        if operation.source().is_directory() || (create && !self.saw_create) {
            self.directory_prep.append(payload).await?;
        }
        self.saw_create |= create;
        if self.payload.bytes.capacity() > CHUNK_BYTES {
            self.payload = Payload::default();
        }
        self.healthy = true;
        Ok(position)
    }

    pub async fn seal(self) -> Result<PlanJournalReader> {
        self.ensure_healthy()?;
        let plan = self.plan.seal().await?;
        let directory_prep = self.directory_prep.seal().await?;
        Ok(PlanJournalReader::new(plan, directory_prep))
    }
}

impl PlanSpool {
    fn new(resident_limit: usize, write_bytes: usize) -> Self {
        Self {
            storage: PlanWriter::Memory(Vec::new()),
            resident_limit,
            write_bytes,
            records: 0,
            end: 0,
        }
    }

    async fn spill(&mut self) -> Result<()> {
        if let PlanWriter::Memory(bytes) = &self.storage {
            let file = tokio::task::spawn_blocking(tempfile::tempfile)
                .await
                .map_err(|error| PlanJournalError::Worker(error.to_string()))??;
            let mut file = tokio::fs::File::from_std(file);
            file.set_max_buf_size(self.write_bytes);
            let mut writer = BufWriter::with_capacity(self.write_bytes, file);
            writer.write_all(bytes).await?;
            self.storage = PlanWriter::Disk(writer);
        }
        Ok(())
    }

    async fn append(&mut self, payload: &[u8]) -> Result<PlanRecordPosition> {
        let payload_bytes = payload.len() as u32;
        let next_end = self
            .end
            .checked_add(reader::HEADER_BYTES + u64::from(payload_bytes))
            .ok_or_else(|| io::Error::other("plan journal length overflow"))?;
        let next_records = self
            .records
            .checked_add(1)
            .ok_or_else(|| io::Error::other("plan journal record count overflow"))?;
        let position = PlanRecordPosition {
            offset: self.end,
            ordinal: self.records,
            payload_bytes,
            digest: reader::record_digest(self.end, self.records, payload_bytes, payload),
        };
        if next_end > self.resident_limit as u64 {
            self.spill().await?;
        }
        let header = position.header();
        match &mut self.storage {
            PlanWriter::Memory(bytes) => {
                reserve_bounded(bytes, next_end as usize, self.resident_limit);
                bytes.extend_from_slice(&header);
                bytes.extend_from_slice(payload);
            }
            PlanWriter::Disk(file) => {
                file.write_all(&header).await?;
                file.write_all(payload).await?;
            }
        }
        // Positions are logical until seal checks the complete extent.
        self.records = next_records;
        self.end = next_end;
        Ok(position)
    }

    async fn seal(self) -> Result<reader::PlanStream> {
        let (storage, len) = match self.storage {
            PlanWriter::Memory(bytes) => {
                let len = bytes.len() as u64;
                (reader::PlanStorage::Memory(bytes), len)
            }
            PlanWriter::Disk(mut writer) => {
                writer.flush().await?;
                let file = writer.into_inner();
                let len = file.metadata().await?.len();
                (reader::PlanStorage::File(file.into_std().await.into()), len)
            }
        };
        if len != self.end {
            return Err(PlanJournalError::InvalidRecord(
                "plan extent differs from completed writes",
            ));
        }
        Ok(reader::PlanStream::new(storage, self.records, self.end))
    }
}

fn reserve_bounded(bytes: &mut Vec<u8>, needed: usize, limit: usize) {
    if needed > bytes.capacity() {
        let capacity = needed.max(bytes.capacity().saturating_mul(2).min(limit));
        bytes.reserve_exact(capacity - bytes.len());
    }
}

#[derive(Default)]
struct Payload {
    bytes: Vec<u8>,
    len: usize,
}

impl Payload {
    fn clear(&mut self) {
        self.bytes.clear();
        self.len = 0;
    }

    fn push(&mut self, byte: u8) {
        self.extend_from_slice(&[byte]);
    }

    fn extend_from_slice(&mut self, bytes: &[u8]) {
        self.len = self.len.saturating_add(bytes.len());
        if self.len <= MAX_RECORD_PAYLOAD {
            let limit = if self.len <= CHUNK_BYTES {
                CHUNK_BYTES
            } else {
                MAX_RECORD_PAYLOAD
            };
            reserve_bounded(&mut self.bytes, self.len, limit);
            self.bytes.extend_from_slice(bytes);
        }
    }

    fn as_slice(&self) -> Result<&[u8]> {
        match self.len {
            0 => Err(PlanJournalError::EmptyRecord),
            len if len > MAX_RECORD_PAYLOAD => Err(PlanJournalError::RecordTooLarge {
                actual: len,
                maximum: MAX_RECORD_PAYLOAD,
            }),
            _ => Ok(&self.bytes),
        }
    }
}

pub(crate) fn encode_operation(operation: &SyncOp) -> Result<Vec<u8>> {
    let mut payload = Payload::default();
    encode_operation_into(operation, &mut payload)?;
    payload.as_slice()?;
    Ok(payload.bytes)
}

fn encode_operation_into(operation: &SyncOp, payload: &mut Payload) -> Result<()> {
    match operation {
        SyncOp::Create {
            source,
            destination_path,
        } => {
            payload.push(0);
            encode_entry(payload, source)?;
            encode_relative_path(payload, destination_path)?;
        }
        SyncOp::Update {
            source,
            destination,
        } => {
            payload.push(1);
            encode_entry(payload, source)?;
            encode_entry(payload, destination)?;
        }
        SyncOp::Replace {
            source,
            destination,
        } => {
            payload.push(2);
            encode_entry(payload, source)?;
            encode_entry(payload, destination)?;
        }
        SyncOp::Metadata {
            source,
            destination,
        } => {
            payload.push(3);
            encode_entry(payload, source)?;
            encode_entry(payload, destination)?;
        }
        SyncOp::Unchanged {
            source,
            destination,
            comparison,
        } => {
            payload.push(5);
            encode_entry(payload, source)?;
            encode_entry(payload, destination)?;
            payload.push(match comparison {
                ContentComparison::Unverified => 0,
                ContentComparison::Blake3 => 1,
            });
        }
        SyncOp::Skip { source, reason } => {
            payload.push(4);
            encode_entry(payload, source)?;
            payload.push(match reason {
                SkipReason::Filtered => 1,
                SkipReason::ExistingOnly => 2,
                SkipReason::DestinationNewer => 3,
                SkipReason::MissingDestination => 4,
            });
        }
        SyncOp::Respell {
            source,
            destination,
            desired_path,
        } => {
            payload.push(6);
            encode_entry(payload, source)?;
            encode_entry(payload, destination)?;
            encode_relative_path(payload, desired_path)?;
        }
    }
    Ok(())
}

pub(crate) fn decode_operation(payload: &[u8]) -> Result<SyncOp> {
    let mut reader = SliceReader::new(payload);
    let operation = match reader.u8()? {
        0 => SyncOp::Create {
            source: decode_entry(&mut reader)?,
            destination_path: decode_relative_path(&mut reader)?,
        },
        1 => SyncOp::Update {
            source: decode_entry(&mut reader)?,
            destination: decode_entry(&mut reader)?,
        },
        2 => SyncOp::Replace {
            source: decode_entry(&mut reader)?,
            destination: decode_entry(&mut reader)?,
        },
        3 => SyncOp::Metadata {
            source: decode_entry(&mut reader)?,
            destination: decode_entry(&mut reader)?,
        },
        4 => {
            let source = decode_entry(&mut reader)?;
            let reason = match reader.u8()? {
                1 => SkipReason::Filtered,
                2 => SkipReason::ExistingOnly,
                3 => SkipReason::DestinationNewer,
                4 => SkipReason::MissingDestination,
                _ => {
                    return Err(PlanJournalError::InvalidRecord(
                        "unknown plan journal skip reason",
                    ))
                }
            };
            SyncOp::Skip { source, reason }
        }
        5 => {
            let source = decode_entry(&mut reader)?;
            let destination = decode_entry(&mut reader)?;
            let comparison = match reader.u8()? {
                0 => ContentComparison::Unverified,
                1 => ContentComparison::Blake3,
                _ => {
                    return Err(PlanJournalError::InvalidRecord(
                        "unknown content comparison",
                    ))
                }
            };
            SyncOp::Unchanged {
                source,
                destination,
                comparison,
            }
        }
        6 => SyncOp::Respell {
            source: decode_entry(&mut reader)?,
            destination: decode_entry(&mut reader)?,
            desired_path: decode_relative_path(&mut reader)?,
        },
        _ => {
            return Err(PlanJournalError::InvalidRecord(
                "unknown plan journal operation kind",
            ))
        }
    };
    reader.finish()?;
    Ok(operation)
}

fn encode_entry(payload: &mut Payload, entry: &Entry) -> Result<()> {
    encode_relative_path(payload, &entry.path)?;
    payload.push(match entry.kind {
        EntryKind::File => 0,
        EntryKind::Directory => 1,
        EntryKind::Symlink => 2,
    });
    payload.extend_from_slice(&entry.size.to_be_bytes());
    encode_timestamp(payload, entry.modified);

    let mut options = 0_u8;
    if entry.unix_mode.is_some() {
        options |= ENTRY_OPTION_MODE;
    }
    if entry.symlink_target.is_some() {
        options |= ENTRY_OPTION_SYMLINK_TARGET;
    }
    if entry.identity.is_some() {
        options |= ENTRY_OPTION_IDENTITY;
    }
    if entry.hardlink_group.is_some() {
        options |= ENTRY_OPTION_HARDLINK_GROUP;
    }
    payload.push(options);

    if let Some(mode) = entry.unix_mode {
        payload.extend_from_slice(&mode.to_be_bytes());
    }
    if let Some(target) = &entry.symlink_target {
        encode_path(payload, target.as_os_str())?;
    }
    if let Some(identity) = entry.identity {
        payload.extend_from_slice(identity.as_bytes());
    }
    if let Some(group) = entry.hardlink_group {
        payload.extend_from_slice(group.as_bytes());
    }
    Ok(())
}

fn decode_entry(reader: &mut SliceReader<'_>) -> Result<Entry> {
    let path = decode_relative_path(reader)?;
    let kind = match reader.u8()? {
        0 => EntryKind::File,
        1 => EntryKind::Directory,
        2 => EntryKind::Symlink,
        _ => {
            return Err(PlanJournalError::InvalidRecord(
                "unknown plan journal entry kind",
            ))
        }
    };
    let size = reader.u64()?;
    let modified = decode_timestamp(reader)?;
    let options = reader.u8()?;
    if options & !ENTRY_OPTION_MASK != 0 {
        return Err(PlanJournalError::InvalidRecord(
            "unknown plan journal entry option bits",
        ));
    }

    let unix_mode = if options & ENTRY_OPTION_MODE != 0 {
        Some(reader.u32()?)
    } else {
        None
    };
    let symlink_target = if options & ENTRY_OPTION_SYMLINK_TARGET != 0 {
        Some(decode_path(reader)?)
    } else {
        None
    };
    let identity = if options & ENTRY_OPTION_IDENTITY != 0 {
        Some(EntryIdentity::from_bytes(reader.array::<32>()?))
    } else {
        None
    };
    let hardlink_group = if options & ENTRY_OPTION_HARDLINK_GROUP != 0 {
        Some(EntryIdentity::from_bytes(reader.array::<32>()?))
    } else {
        None
    };

    Ok(Entry {
        path,
        kind,
        size,
        modified,
        unix_mode,
        symlink_target,
        identity,
        hardlink_group,
    })
}

fn encode_timestamp(payload: &mut Payload, timestamp: Timestamp) {
    payload.extend_from_slice(&timestamp.seconds().to_be_bytes());
    payload.extend_from_slice(&timestamp.nanoseconds().to_be_bytes());
}

fn decode_timestamp(reader: &mut SliceReader<'_>) -> Result<Timestamp> {
    Ok(Timestamp::new(reader.i64()?, reader.u32()?)?)
}

fn encode_relative_path(payload: &mut Payload, path: &RelativePath) -> Result<()> {
    encode_path(payload, path.as_path().as_os_str())
}

fn decode_relative_path(reader: &mut SliceReader<'_>) -> Result<RelativePath> {
    Ok(RelativePath::new(decode_path(reader)?)?)
}

#[cfg(not(windows))]
fn encode_path(payload: &mut Payload, path: &OsStr) -> Result<()> {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_bytes()
    };
    #[cfg(not(unix))]
    let encoded = super::native_path::encode(path);
    #[cfg(not(unix))]
    let bytes = encoded.as_slice();
    encode_path_len(payload, bytes.len())?;
    payload.extend_from_slice(bytes);
    Ok(())
}

#[cfg(windows)]
fn encode_path(payload: &mut Payload, path: &OsStr) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let len = path.encode_wide().count().saturating_mul(2);
    encode_path_len(payload, len)?;
    for unit in path.encode_wide() {
        payload.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(())
}

fn encode_path_len(payload: &mut Payload, len: usize) -> Result<()> {
    let len = u32::try_from(len).map_err(|_| PlanJournalError::RecordTooLarge {
        actual: len,
        maximum: MAX_RECORD_PAYLOAD,
    })?;
    payload.extend_from_slice(&len.to_be_bytes());
    Ok(())
}

fn decode_path(reader: &mut SliceReader<'_>) -> Result<PathBuf> {
    let len = reader.u32()? as usize;
    Ok(super::native_path::decode(reader.take(len)?)?)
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
            .ok_or(PlanJournalError::InvalidRecord("record length overflow"))?;
        let value = self
            .payload
            .get(self.offset..end)
            .ok_or(PlanJournalError::InvalidRecord(
                "truncated plan journal record",
            ))?;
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

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.array::<8>()?))
    }

    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_be_bytes(self.array::<8>()?))
    }

    fn finish(self) -> Result<()> {
        if self.offset != self.payload.len() {
            return Err(PlanJournalError::InvalidRecord(
                "trailing bytes in plan journal record",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn path(value: &str) -> RelativePath {
        RelativePath::new(PathBuf::from(value)).unwrap()
    }

    fn file(value: &str, size: u64, byte: u8) -> Entry {
        let mut entry = Entry::file(path(value), size, Timestamp::new(12, 34).unwrap());
        entry.unix_mode = Some(0o640);
        entry.identity = Some(EntryIdentity::from_bytes([byte; 32]));
        entry.hardlink_group = Some(EntryIdentity::from_bytes([byte.wrapping_add(1); 32]));
        entry
    }

    #[tokio::test]
    async fn semantic_operations_round_trip_in_forward_order() {
        let source = file("dir/file", 12, 1);
        let destination = file("renamed/file", 8, 2);
        let mut link = Entry::symlink(
            path("link"),
            PathBuf::from("../target"),
            Timestamp::new(55, 66).unwrap(),
        );
        link.unix_mode = Some(0o777);
        link.identity = Some(EntryIdentity::from_bytes([3; 32]));

        let operations = vec![
            SyncOp::Create {
                source: source.clone(),
                destination_path: path("renamed/file"),
            },
            SyncOp::Update {
                source: source.clone(),
                destination: destination.clone(),
            },
            SyncOp::Replace {
                source: link,
                destination: destination.clone(),
            },
            SyncOp::Metadata {
                source: source.clone(),
                destination,
            },
            SyncOp::Unchanged {
                source: file("equal", 12, 3),
                destination: file("equal", 12, 4),
                comparison: ContentComparison::Blake3,
            },
            SyncOp::Respell {
                source: file("source/wanted", 12, 5),
                destination: file("dest/Wanted", 12, 6),
                desired_path: path("dest/wanted"),
            },
            SyncOp::Skip {
                source: file("skip", 1, 0xBB),
                reason: SkipReason::DestinationNewer,
            },
            SyncOp::Skip {
                source: file("missing", 1, 0xCC),
                reason: SkipReason::MissingDestination,
            },
        ];

        let mut journal = PlanJournal::new().await.unwrap();
        for operation in &operations {
            journal.append(operation).await.unwrap();
        }
        let mut reader = journal.seal().await.unwrap();
        for expected in operations {
            assert_eq!(reader.next().await.unwrap(), Some(expected));
        }
        assert_eq!(reader.next().await.unwrap(), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn journal_preserves_non_utf8_relative_paths() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let raw = OsString::from_vec(vec![b'f', 0x80, b'o']);
        let relative = RelativePath::new(PathBuf::from(raw)).unwrap();
        let mut source = file("f", 1, 0x80);
        source.path = relative.clone();
        let operation = SyncOp::Skip {
            source,
            reason: SkipReason::Filtered,
        };
        let mut journal = PlanJournal::new().await.unwrap();
        journal.append(&operation).await.unwrap();
        let mut reader = journal.seal().await.unwrap();
        assert_eq!(reader.next().await.unwrap(), Some(operation));
        assert_eq!(reader.next().await.unwrap(), None);
        assert_eq!(relative.as_path().components().count(), 1);
    }

    #[tokio::test]
    async fn oversized_record_is_rejected_before_write() {
        let mut entry = Entry::symlink(
            path("link"),
            PathBuf::from("x".repeat(MAX_RECORD_PAYLOAD)),
            Timestamp::UNIX_EPOCH,
        );
        entry.identity = Some(EntryIdentity::from_bytes([4; 32]));
        let mut journal = PlanJournal::new().await.unwrap();
        let error = journal
            .append(&SyncOp::Create {
                source: entry,
                destination_path: path("link"),
            })
            .await
            .unwrap_err();
        assert!(matches!(error, PlanJournalError::RecordTooLarge { .. }));
        assert!(
            journal.seal().await.is_err(),
            "a failed append cannot omit a planned action"
        );
    }

    #[tokio::test]
    async fn corrupt_record_length_is_rejected_before_allocation() {
        let mut journal = PlanJournal::new().await.unwrap();
        journal
            .append(&SyncOp::Skip {
                source: file("skip", 1, 0xAA),
                reason: SkipReason::Filtered,
            })
            .await
            .unwrap();
        let mut reader = journal.seal().await.unwrap();
        use std::io::{Seek, SeekFrom, Write};
        let mut file = reader.file().try_clone().unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(&u32::try_from(MAX_RECORD_PAYLOAD + 1).unwrap().to_be_bytes())
            .unwrap();

        let error = reader.next().await.unwrap_err();
        assert!(matches!(error, PlanJournalError::RecordTooLarge { .. }));
    }

    #[tokio::test]
    async fn positioned_replay_preserves_sequential_cursor_and_original_payload() {
        let operations = ["a", "b", "c"].map(|name| SyncOp::Skip {
            source: file(name, 1, 0xAA),
            reason: SkipReason::Filtered,
        });
        let mut writer = PlanJournal::new().await.unwrap();
        let mut positions = Vec::new();
        for op in &operations {
            positions.push(writer.append(op).await.unwrap());
        }
        let mut reader = writer.seal().await.unwrap();
        assert_eq!(reader.read_at(positions[2]).await.unwrap(), operations[2]);
        assert_eq!(reader.next().await.unwrap(), Some(operations[0].clone()));
        assert_eq!(reader.read_at(positions[0]).await.unwrap(), operations[0]);
        assert_eq!(reader.next().await.unwrap(), Some(operations[1].clone()));
        reader.rewind().unwrap();
        assert_eq!(reader.next().await.unwrap(), Some(operations[0].clone()));
    }

    #[tokio::test]
    async fn payload_corruption_is_rejected_before_and_during_replay() {
        use std::io::{Seek, SeekFrom, Write};
        for after_gate in [false, true] {
            let operations = ["a", "b"].map(|name| SyncOp::Skip {
                source: file(name, 1, 0xAA),
                reason: SkipReason::Filtered,
            });
            let mut writer = PlanJournal::new().await.unwrap();
            let first = writer.append(&operations[0]).await.unwrap();
            let second = writer.append(&operations[1]).await.unwrap();
            let mut reader = writer.seal().await.unwrap();
            if after_gate {
                // A preceding validation pass must not cache later payload reads.
                reader.read_at(first).await.unwrap();
                reader.read_at(second).await.unwrap();
            }
            let target = if after_gate { second } else { first };
            let replacement = SyncOp::Skip {
                source: file("x", 1, 0xAA),
                reason: SkipReason::Filtered,
            };
            let mut data = reader.file().try_clone().unwrap();
            data.seek(SeekFrom::Start(target.offset + reader::HEADER_BYTES))
                .unwrap();
            data.write_all(&encode_operation(&replacement).unwrap())
                .unwrap();
            // Positioned preflight must never populate the sequential chunk.
            if after_gate {
                assert_eq!(reader.next().await.unwrap(), Some(operations[0].clone()));
            }
            assert!(reader.next_record().await.is_err());
            assert!(reader.rewind().is_err());
        }
    }

    #[tokio::test]
    async fn all_record_positions_survive_reverse_and_sequential_replay() {
        for count in [0, 1, 2, 3, 7, 8, 9, 63, 64, 65] {
            let mut writer = PlanJournal::new().await.unwrap();
            let mut positions = Vec::new();
            for ordinal in 0..count {
                let operation = SyncOp::Skip {
                    source: file(&format!("f-{ordinal}"), 1, 0xAA),
                    reason: SkipReason::Filtered,
                };
                positions.push((writer.append(&operation).await.unwrap(), operation));
            }
            let mut reader = writer.seal().await.unwrap();
            for (position, operation) in positions.iter().rev() {
                assert_eq!(reader.read_at(*position).await.unwrap(), *operation);
            }
            for (_, operation) in positions {
                assert_eq!(reader.next().await.unwrap(), Some(operation));
            }
            assert_eq!(reader.next().await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn positioned_replay_never_adopts_a_substituted_header_checksum() {
        use std::io::{Seek, SeekFrom, Write};
        let mut writer = PlanJournal::new().await.unwrap();
        let operation = SyncOp::Skip {
            source: file("a", 1, 0xAA),
            reason: SkipReason::Filtered,
        };
        let position = writer.append(&operation).await.unwrap();
        let mut reader = writer.seal().await.unwrap();
        let replacement = SyncOp::Skip {
            source: file("x", 1, 0xAA),
            reason: SkipReason::Filtered,
        };
        let payload = encode_operation(&replacement).unwrap();
        let mut data = reader.file().try_clone().unwrap();
        data.seek(SeekFrom::Start(reader::HEADER_BYTES)).unwrap();
        data.write_all(&payload).unwrap();
        data.seek(SeekFrom::Start(12)).unwrap();
        data.write_all(&reader::record_digest(
            position.offset,
            position.ordinal,
            position.payload_bytes,
            &payload,
        ))
        .unwrap();
        // The replacement is internally consistent, but this read still owns
        // the original locator. Sequential replay makes no historical claim.
        assert!(reader.read_at(position).await.is_err());
        assert!(reader.next().await.is_err());
        assert!(reader.rewind().is_err());
    }

    #[tokio::test]
    async fn invalid_saved_positions_poison_replay() {
        for fault in ["ordinal", "offset", "length", "digest"] {
            let op = SyncOp::Skip {
                source: file("a", 1, 0xAA),
                reason: SkipReason::Filtered,
            };
            let mut writer = PlanJournal::new().await.unwrap();
            let mut position = writer.append(&op).await.unwrap();
            let mut reader = writer.seal().await.unwrap();
            match fault {
                "ordinal" => position.ordinal += 1,
                "offset" => position.offset = u64::MAX,
                "length" => position.payload_bytes += 1,
                "digest" => position.digest[0] ^= 1,
                _ => unreachable!(),
            }
            assert!(reader.read_at(position).await.is_err(), "{fault}");
            assert!(
                reader.next().await.is_err(),
                "{fault} authorized later replay"
            );
            assert!(reader.rewind().is_err(), "{fault} authorized rewind");
        }
    }

    #[tokio::test]
    async fn damaged_inline_headers_poison_sequential_and_positioned_reads() {
        use std::io::{Read, Seek, SeekFrom, Write};
        for positioned in [false, true] {
            for fault in ["checksum", "ordinal", "zero", "final_boundary"] {
                let mut writer = PlanJournal::new().await.unwrap();
                let operation = SyncOp::Skip {
                    source: file("a", 1, 0xAA),
                    reason: SkipReason::Filtered,
                };
                let position = writer.append(&operation).await.unwrap();
                let mut reader = writer.seal().await.unwrap();
                let mut file = reader.file().try_clone().unwrap();
                file.seek(SeekFrom::Start(0)).unwrap();
                match fault {
                    "checksum" => {
                        file.seek(SeekFrom::Start(12)).unwrap();
                        let mut byte = [0];
                        file.read_exact(&mut byte).unwrap();
                        file.seek(SeekFrom::Start(12)).unwrap();
                        file.write_all(&[byte[0] ^ 1]).unwrap();
                    }
                    "ordinal" => {
                        file.seek(SeekFrom::Start(4)).unwrap();
                        file.write_all(&1_u64.to_be_bytes()).unwrap();
                    }
                    "zero" => file.write_all(&0_u32.to_be_bytes()).unwrap(),
                    "final_boundary" => file
                        .write_all(&(position.payload_bytes - 1).to_be_bytes())
                        .unwrap(),
                    _ => unreachable!(),
                }
                if positioned {
                    assert!(reader.read_at(position).await.is_err(), "{fault}");
                } else {
                    assert!(reader.next().await.is_err(), "{fault}");
                }
                assert!(reader.next().await.is_err());
                assert!(reader.read_at(position).await.is_err());
                assert!(reader.rewind().is_err());
            }
        }
    }

    #[tokio::test]
    async fn sealed_counts_and_extents_reject_early_end_and_extra_bytes() {
        use std::io::{Seek, SeekFrom, Write};
        for count in [0, 1, 2] {
            for truncate in [false, true] {
                if count == 0 && truncate {
                    continue;
                }
                let mut writer = PlanJournal::new().await.unwrap();
                for _ in 0..count {
                    writer
                        .append(&SyncOp::Skip {
                            source: file("a", 1, 0xAA),
                            reason: SkipReason::Filtered,
                        })
                        .await
                        .unwrap();
                }
                let mut reader = writer.seal().await.unwrap();
                let mut file = reader.file().try_clone().unwrap();
                if truncate {
                    file.set_len(file.metadata().unwrap().len() - 1).unwrap();
                } else {
                    file.seek(SeekFrom::End(0)).unwrap();
                    file.write_all(&[0]).unwrap();
                }
                assert!(reader.next().await.is_err());
                assert!(reader.rewind().is_err());
            }
        }
        let mut writer = PlanJournal::new().await.unwrap();
        for _ in 0..2 {
            writer
                .append(&SyncOp::Skip {
                    source: file("a", 1, 0xAA),
                    reason: SkipReason::Filtered,
                })
                .await
                .unwrap();
        }
        let mut reader = writer.seal().await.unwrap();
        let mut file = reader.file().try_clone().unwrap();
        // A nonfinal header cannot swallow the rest of the sealed file. Reject
        // its count/extent inconsistency before reading or decoding that payload.
        let rest = u32::try_from(file.metadata().unwrap().len() - reader::HEADER_BYTES).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(&rest.to_be_bytes()).unwrap();
        assert!(matches!(
            reader.next().await,
            Err(PlanJournalError::InvalidRecord(
                "plan record count differs from sealed extent"
            ))
        ));
        assert!(reader.rewind().is_err());
    }

    #[tokio::test]
    async fn execution_replays_small_sealed_plans_in_memory_and_keeps_large_plans_on_disk() {
        for (profile, count, resident) in [
            (ProcessProfile::Normal, 2, true),
            (ProcessProfile::Normal, 10_000, true),
            (ProcessProfile::Normal, 35_000, false),
            (ProcessProfile::Constrained, 2, true),
            (ProcessProfile::Constrained, 8192, false),
        ] {
            let operation = SyncOp::Skip {
                source: file("a", 1, 0xAA),
                reason: SkipReason::Filtered,
            };
            let mut writer = PlanJournal::for_profile(profile);
            let first = writer.append(&operation).await.unwrap();
            let mut last = first;
            for _ in 1..count {
                last = writer.append(&operation).await.unwrap();
            }
            let mut reader = writer.seal().await.unwrap();
            assert_eq!(reader.is_resident(), resident);
            assert_eq!(reader.read_at(last).await.unwrap(), operation);
            let record = reader.next_record().await.unwrap().unwrap();
            assert_eq!(record.position, first);
            assert_eq!(record.operation, operation);
            reader.rewind().unwrap();
            assert_eq!(reader.next().await.unwrap(), Some(operation));
        }
    }

    #[cfg(unix)]
    fn symlink_record(wire_bytes: usize) -> SyncOp {
        let mut entry = Entry::symlink(path("link"), PathBuf::new(), Timestamp::UNIX_EPOCH);
        let empty = SyncOp::Skip {
            source: entry.clone(),
            reason: SkipReason::Filtered,
        };
        let overhead = reader::HEADER_BYTES as usize + encode_operation(&empty).unwrap().len();
        entry.symlink_target = Some(PathBuf::from("x".repeat(wire_bytes - overhead)));
        SyncOp::Skip {
            source: entry,
            reason: SkipReason::Filtered,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spilled_records_straddle_headers_and_payloads_and_span_multiple_chunks() {
        for distance in [1, reader::HEADER_BYTES as usize + 3] {
            let mut journal = PlanJournal::new().await.unwrap();
            let operations = [
                symlink_record(CHUNK_BYTES - distance),
                symlink_record(128),
                symlink_record(2 * CHUNK_BYTES + 7),
                symlink_record(128),
            ];
            for operation in &operations {
                journal.append(operation).await.unwrap();
            }
            let mut reader = journal.seal().await.unwrap();
            for operation in operations {
                assert_eq!(reader.next().await.unwrap(), Some(operation));
            }
            assert_eq!(reader.next().await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn directory_preparation_reads_only_its_spilled_stream_and_leaves_main_cursor_alone() {
        let mut journal = PlanJournal::for_profile(ProcessProfile::Constrained);
        let leaf = SyncOp::Skip {
            source: file("leaf", 1, 1),
            reason: SkipReason::Filtered,
        };
        let mut directories = Vec::new();
        for index in 0..1500 {
            journal.append(&leaf).await.unwrap();
            let directory = path(&format!("dir-{index}"));
            let operation = SyncOp::Create {
                source: Entry::directory(directory.clone(), Timestamp::UNIX_EPOCH),
                destination_path: directory,
            };
            journal.append(&operation).await.unwrap();
            directories.push(operation);
        }
        let mut reader = journal.seal().await.unwrap();
        assert!(!reader.is_resident());
        assert!(reader.directory_file().is_some());

        // A bad leaf in the main stream can only be observed by main replay.
        use std::io::{Seek, Write};
        let mut main = reader.file().try_clone().unwrap();
        main.rewind().unwrap();
        main.write_all(&[0; 4]).unwrap();
        for directory in directories {
            assert_eq!(reader.next_directory_prep().await.unwrap(), Some(directory));
        }
        assert_eq!(reader.next_directory_prep().await.unwrap(), None);
        assert!(matches!(
            reader.next().await,
            Err(PlanJournalError::EmptyRecord)
        ));
        assert!(reader.next_directory_prep().await.is_err());
    }

    #[tokio::test]
    async fn spilled_directory_corruption_poison_stops_main_replay() {
        use std::io::{Seek, SeekFrom, Write};

        let mut journal = PlanJournal::buffered();
        let directory = path("dir");
        let operation = SyncOp::Create {
            source: Entry::directory(directory.clone(), Timestamp::UNIX_EPOCH),
            destination_path: directory,
        };
        let first = journal.append(&operation).await.unwrap();
        for _ in 0..500 {
            journal.append(&operation).await.unwrap();
        }

        let mut reader = journal.seal().await.unwrap();
        let mut file = reader.directory_file().unwrap().try_clone().unwrap();
        file.seek(SeekFrom::Start(reader::HEADER_BYTES)).unwrap();
        file.write_all(&[0xff]).unwrap();

        assert!(reader.next_directory_prep().await.is_err());
        assert!(reader.next().await.is_err());
        assert!(reader.read_at(first).await.is_err());
        assert!(reader.rewind().is_err());
    }

    #[tokio::test]
    async fn directory_preparation_keeps_first_leaf_create_in_order() {
        let mut journal = PlanJournal::buffered();
        let directory = path("dir");
        let operations = [
            SyncOp::Skip {
                source: Entry::directory(directory.clone(), Timestamp::UNIX_EPOCH),
                reason: SkipReason::Filtered,
            },
            SyncOp::Create {
                source: file("leaf", 1, 1),
                destination_path: path("leaf"),
            },
            SyncOp::Create {
                source: file("leaf-2", 1, 1),
                destination_path: path("leaf-2"),
            },
            SyncOp::Create {
                source: Entry::directory(directory.clone(), Timestamp::UNIX_EPOCH),
                destination_path: directory,
            },
        ];
        for operation in &operations {
            journal.append(operation).await.unwrap();
        }
        let mut reader = journal.seal().await.unwrap();
        for index in [0, 1, 3] {
            assert_eq!(
                reader.next_directory_prep().await.unwrap(),
                Some(operations[index].clone())
            );
        }
        assert_eq!(reader.next_directory_prep().await.unwrap(), None);
        for operation in operations {
            assert_eq!(reader.next().await.unwrap(), Some(operation));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn corruption_mid_chunk_and_truncation_on_refill_are_terminal() {
        use std::io::{Seek, SeekFrom, Write};

        for truncate in [false, true] {
            let mut journal = PlanJournal::new().await.unwrap();
            let chunk = symlink_record(CHUNK_BYTES);
            let small = symlink_record(128);
            let first = journal.append(&chunk).await.unwrap();
            journal.append(&small).await.unwrap();
            let target = journal.append(&small).await.unwrap();
            let mut reader = journal.seal().await.unwrap();
            assert_eq!(reader.next().await.unwrap(), Some(chunk));

            let mut file = reader.file().try_clone().unwrap();
            if truncate {
                file.set_len(target.offset + reader::HEADER_BYTES + 1)
                    .unwrap();
            } else {
                file.seek(SeekFrom::Start(target.offset + reader::HEADER_BYTES))
                    .unwrap();
                file.write_all(&[0xff]).unwrap();
                assert_eq!(reader.next().await.unwrap(), Some(small));
            }
            assert!(reader.next().await.is_err());
            assert!(reader.next().await.is_err());
            assert!(reader.read_at(first).await.is_err());
            assert!(reader.rewind().is_err());
        }
    }

    #[test]
    fn cancelled_read_poison_survives_successful_blocking_work() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let operation = SyncOp::Skip {
                source: file("a", 1, 1),
                reason: SkipReason::Filtered,
            };
            for positioned in [false, true] {
                let mut journal = PlanJournal::new().await.unwrap();
                let position = journal.append(&operation).await.unwrap();
                let mut reader = journal.seal().await.unwrap();
                let (ready, started) = tokio::sync::oneshot::channel();
                let (release, wait) = std::sync::mpsc::channel();
                let worker = tokio::task::spawn_blocking(move || {
                    ready.send(()).unwrap();
                    wait.recv().unwrap();
                });
                started.await.unwrap();
                {
                    let read = async {
                        if positioned {
                            reader.read_at(position).await.map(Some)
                        } else {
                            reader.next().await
                        }
                    };
                    tokio::pin!(read);
                    assert!(futures::poll!(&mut read).is_pending());
                }
                release.send(()).unwrap();
                worker.await.unwrap();
                // Wait for the queued native read to finish before checking.
                tokio::task::spawn_blocking(|| {}).await.unwrap();
                assert!(reader.rewind().is_err());
                assert!(reader.read_at(position).await.is_err());
                assert!(reader.next_directory_prep().await.is_err());
            }
        });
    }

    #[tokio::test]
    async fn native_write_failure_leaves_the_plan_unsealable() {
        let fixture = tempfile::NamedTempFile::new().unwrap();
        let mut writer = PlanJournal::new().await.unwrap();
        writer.plan.storage = PlanWriter::Disk(BufWriter::new(tokio::fs::File::from_std(
            std::fs::File::open(fixture.path()).unwrap(),
        )));
        let operation = SyncOp::Skip {
            source: file("a", 1, 0xAA),
            reason: SkipReason::Filtered,
        };
        writer.append(&operation).await.unwrap();
        assert!(matches!(writer.seal().await, Err(PlanJournalError::Io(_))));
        assert_eq!(std::fs::metadata(fixture.path()).unwrap().len(), 0);
    }

    #[test]
    fn cancelled_append_during_native_write_cannot_seal() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let scratch = tempfile::tempfile().unwrap();
            let mut writer = PlanJournal::buffered();
            writer.plan.storage = PlanWriter::Disk(BufWriter::with_capacity(
                1,
                tokio::fs::File::from_std(scratch),
            ));
            let operation = SyncOp::Skip {
                source: file("a", 1, 0xAA),
                reason: SkipReason::Filtered,
            };
            let (ready, started) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let worker = tokio::task::spawn_blocking(move || {
                ready.send(()).unwrap();
                wait.recv().unwrap();
            });
            started.await.unwrap();
            {
                let append = writer.append(&operation);
                tokio::pin!(append);
                assert!(futures::poll!(&mut append).is_pending());
            }
            release.send(()).unwrap();
            worker.await.unwrap();
            assert!(writer.append(&operation).await.is_err());
            assert!(writer.seal().await.is_err());
        });
    }

    #[test]
    fn decoder_rejects_trailing_bytes_and_unknown_tags() {
        let operation = SyncOp::Skip {
            source: file("skip", 1, 0xAA),
            reason: SkipReason::Filtered,
        };
        let mut payload = encode_operation(&operation).unwrap();
        payload.push(0);
        assert!(decode_operation(&payload).is_err());
        assert!(decode_operation(&[255]).is_err());
        assert_eq!(Path::new("skip"), operation.path().as_path());
    }
}
