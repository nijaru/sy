//! Positioned plan reads: cloned descriptors must never share a seek cursor.
//! Inline checksums detect ordinary corruption, not authenticated append history.
use super::{decode_operation, PlanJournalError, Result, CHUNK_BYTES, MAX_RECORD_PAYLOAD};
use crate::engine::domain::SyncOp;
use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub(super) const HEADER_BYTES: u64 = 44;

/// A bounded record locator and checksum, not SOURCE or mutation authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PlanRecordPosition {
    pub(crate) offset: u64,
    pub(crate) ordinal: u64,
    pub(crate) payload_bytes: u32,
    pub(crate) digest: [u8; 32],
}

impl PlanRecordPosition {
    pub(super) fn header(self) -> [u8; HEADER_BYTES as usize] {
        let mut bytes = [0; HEADER_BYTES as usize];
        bytes[..4].copy_from_slice(&self.payload_bytes.to_be_bytes());
        bytes[4..12].copy_from_slice(&self.ordinal.to_be_bytes());
        bytes[12..].copy_from_slice(&self.digest);
        bytes
    }
}

pub(super) fn record_digest(offset: u64, ordinal: u64, length: u32, payload: &[u8]) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(b"sy/plan-journal/v1\0");
    hash.update(&offset.to_be_bytes());
    hash.update(&ordinal.to_be_bytes());
    hash.update(&length.to_be_bytes());
    hash.update(payload);
    *hash.finalize().as_bytes()
}

pub(crate) struct PlanRecord {
    pub(crate) position: PlanRecordPosition,
    pub(crate) operation: SyncOp,
}

pub struct PlanJournalReader {
    plan: PlanStream,
    directory_prep: Option<PlanStream>,
    chunk: Chunk,
    healthy: Arc<AtomicBool>,
    positioned_read: Arc<tokio::sync::Mutex<()>>,
}

pub(super) struct PlanStream {
    storage: PlanStorage,
    records: u64,
    end: u64,
    ordinal: u64,
    offset: u64,
}

pub(super) enum PlanStorage {
    File(Arc<File>),
    Memory(Vec<u8>),
}

impl PlanJournalReader {
    pub(super) fn new(plan: PlanStream, directory_prep: PlanStream) -> Self {
        Self {
            plan,
            directory_prep: Some(directory_prep),
            chunk: Chunk::default(),
            healthy: Arc::new(AtomicBool::new(true)),
            positioned_read: Arc::default(),
        }
    }

    pub(crate) fn rewind(&mut self) -> Result<()> {
        let guard = ReadGuard::new(&self.healthy)?;
        self.plan.ordinal = 0;
        self.plan.offset = 0;
        self.chunk.file = None;
        guard.finish();
        Ok(())
    }

    pub async fn next(&mut self) -> Result<Option<SyncOp>> {
        Ok(self.next_record().await?.map(|record| record.operation))
    }

    pub(crate) async fn next_record(&mut self) -> Result<Option<PlanRecord>> {
        let guard = ReadGuard::new(&self.healthy)?;
        let record = self.plan.next(&mut self.chunk).await?;
        guard.finish();
        Ok(record)
    }

    pub(crate) async fn next_directory_prep(&mut self) -> Result<Option<SyncOp>> {
        let guard = ReadGuard::new(&self.healthy)?;
        let operation = if let Some(stream) = &mut self.directory_prep {
            match stream.next(&mut self.chunk).await? {
                Some(record) => Some(record.operation),
                None => {
                    self.directory_prep = None;
                    self.chunk.file = None;
                    None
                }
            }
        } else {
            None
        };
        guard.finish();
        Ok(operation)
    }

    /// Verify the original locator independently of either replay cursor.
    pub(crate) async fn read_at(&self, position: PlanRecordPosition) -> Result<SyncOp> {
        let guard = ReadGuard::new(&self.healthy)?;
        let read = match &self.plan.storage {
            PlanStorage::Memory(bytes) => {
                self.plan
                    .read_resident(bytes, position.offset, position.ordinal, Some(position))
            }
            PlanStorage::File(file) => {
                // Share one record workspace even if callers issue positioned
                // reads concurrently. Move the permit into the blocking job so
                // cancelling its join cannot release that workspace early.
                let permit = self.positioned_read.clone().lock_owned().await;
                let healthy = Arc::clone(&self.healthy);
                let file = Arc::clone(file);
                let (records, end) = (self.plan.records, self.plan.end);
                blocking(move || {
                    let _permit = permit;
                    let read = ReadGuard::new(&healthy)?;
                    let record = read_positioned(&file, position, records, end)?;
                    read.finish();
                    Ok(record)
                })
                .await
            }
        }?;
        if !self.healthy.load(Ordering::Relaxed) {
            return Err(PlanJournalError::InvalidRecord("poisoned plan journal"));
        }
        guard.finish();
        Ok(read.operation)
    }

    #[cfg(test)]
    pub(super) fn is_resident(&self) -> bool {
        matches!(self.plan.storage, PlanStorage::Memory(_))
    }

    #[cfg(test)]
    pub(super) fn file(&self) -> &File {
        match &self.plan.storage {
            PlanStorage::File(file) => file,
            PlanStorage::Memory(_) => panic!("test requires a disk-backed plan"),
        }
    }

    #[cfg(test)]
    pub(super) fn directory_file(&self) -> Option<&File> {
        match &self.directory_prep.as_ref()?.storage {
            PlanStorage::File(file) => Some(file),
            PlanStorage::Memory(_) => None,
        }
    }
}

// Arming before the first await makes a failed or cancelled replay terminal,
// even if the blocking refill itself eventually succeeds.
struct ReadGuard<'a>(Option<&'a AtomicBool>);

impl<'a> ReadGuard<'a> {
    fn new(healthy: &'a AtomicBool) -> Result<Self> {
        if healthy.load(Ordering::Relaxed) {
            Ok(Self(Some(healthy)))
        } else {
            Err(PlanJournalError::InvalidRecord("poisoned plan journal"))
        }
    }

    fn finish(mut self) {
        self.0 = None;
    }
}

impl Drop for ReadGuard<'_> {
    fn drop(&mut self) {
        if let Some(healthy) = &self.0 {
            healthy.store(false, Ordering::Relaxed);
        }
    }
}

impl PlanStream {
    pub(super) fn new(storage: PlanStorage, records: u64, end: u64) -> Self {
        Self {
            storage,
            records,
            end,
            ordinal: 0,
            offset: 0,
        }
    }

    async fn next(&mut self, chunk: &mut Chunk) -> Result<Option<PlanRecord>> {
        if self.ordinal == self.records {
            if self.offset != self.end {
                return Err(PlanJournalError::InvalidRecord(
                    "trailing bytes after final plan journal record",
                ));
            }
            if let PlanStorage::File(file) = &self.storage {
                let file = Arc::clone(file);
                let end = self.end;
                blocking(move || check_extent(&file, end)).await?;
            }
            return Ok(None);
        }
        let record = match &self.storage {
            PlanStorage::Memory(bytes) => {
                self.read_resident(bytes, self.offset, self.ordinal, None)?
            }
            PlanStorage::File(file) => {
                let mut header = [0; HEADER_BYTES as usize];
                validate_header_position(self.offset, self.ordinal, self.records, self.end)?;
                chunk
                    .copy_exact(file, self.end, self.offset, &mut header)
                    .await?;
                let position =
                    parse_header(&header, self.offset, self.ordinal, self.records, self.end)?;
                let start = self.offset + HEADER_BYTES;
                let len = position.payload_bytes as usize;
                let bytes = chunk.available(file, self.end, start).await?;
                if let Some(payload) = bytes.get(..len) {
                    decode_record(position, payload)?
                } else {
                    // Only boundary-spanning records need assembly. The header
                    // was already validated against the sealed extent and cap.
                    let mut payload = vec![0; len];
                    payload[..bytes.len()].copy_from_slice(bytes);
                    let copied = bytes.len();
                    chunk
                        .copy_exact(
                            file,
                            self.end,
                            start + copied as u64,
                            &mut payload[copied..],
                        )
                        .await?;
                    decode_record(position, &payload)?
                }
            }
        };
        self.offset += HEADER_BYTES + u64::from(record.position.payload_bytes);
        self.ordinal += 1;
        Ok(Some(record))
    }

    fn read_resident(
        &self,
        bytes: &[u8],
        offset: u64,
        ordinal: u64,
        expected: Option<PlanRecordPosition>,
    ) -> Result<PlanRecord> {
        validate_header_position(offset, ordinal, self.records, self.end)?;
        let header = resident_slice(bytes, offset, HEADER_BYTES as usize)?;
        let position = parse_header(header, offset, ordinal, self.records, self.end)?;
        if expected.is_some_and(|expected| expected != position) {
            return Err(PlanJournalError::InvalidRecord(
                "plan position differs from record",
            ));
        }
        let payload = resident_slice(
            bytes,
            offset + HEADER_BYTES,
            position.payload_bytes as usize,
        )?;
        decode_record(position, payload)
    }
}

#[derive(Default)]
struct Chunk {
    file: Option<Arc<File>>,
    offset: u64,
    bytes: Vec<u8>,
}

impl Chunk {
    async fn available(&mut self, file: &Arc<File>, end: u64, offset: u64) -> Result<&[u8]> {
        let same_file = self
            .file
            .as_ref()
            .is_some_and(|held| Arc::ptr_eq(held, file));
        if let Some(start) = offset
            .checked_sub(self.offset)
            .filter(|start| same_file && *start < self.bytes.len() as u64)
        {
            return Ok(&self.bytes[start as usize..]);
        }
        if offset >= end {
            return Err(PlanJournalError::InvalidRecord(
                "plan refill outside sealed extent",
            ));
        }
        let file = Arc::clone(file);
        let mut bytes = std::mem::take(&mut self.bytes);
        let worker_file = Arc::clone(&file);
        self.bytes = blocking(move || {
            check_extent(&worker_file, end)?;
            let len = (end - offset).min(CHUNK_BYTES as u64) as usize;
            if len > bytes.capacity() {
                bytes.reserve_exact(CHUNK_BYTES - bytes.len());
            }
            bytes.resize(len, 0);
            read_exact_at(&worker_file, &mut bytes, offset)?;
            Ok(bytes)
        })
        .await?;
        self.file = Some(file);
        self.offset = offset;
        Ok(&self.bytes)
    }

    async fn copy_exact(
        &mut self,
        file: &Arc<File>,
        end: u64,
        mut offset: u64,
        mut dst: &mut [u8],
    ) -> Result<()> {
        while !dst.is_empty() {
            let bytes = self.available(file, end, offset).await?;
            let count = bytes.len().min(dst.len());
            dst[..count].copy_from_slice(&bytes[..count]);
            offset += count as u64;
            dst = &mut dst[count..];
        }
        Ok(())
    }
}

fn read_positioned(
    file: &File,
    position: PlanRecordPosition,
    records: u64,
    end: u64,
) -> Result<PlanRecord> {
    check_extent(file, end)?;
    let mut header = [0; HEADER_BYTES as usize];
    validate_header_position(position.offset, position.ordinal, records, end)?;
    read_exact_at(file, &mut header, position.offset)?;
    if parse_header(&header, position.offset, position.ordinal, records, end)? != position {
        return Err(PlanJournalError::InvalidRecord(
            "plan position differs from record",
        ));
    }
    let mut payload = vec![0; position.payload_bytes as usize];
    read_exact_at(file, &mut payload, position.offset + HEADER_BYTES)?;
    decode_record(position, &payload)
}

fn check_extent(file: &File, end: u64) -> Result<()> {
    if file.metadata()?.len() != end {
        return Err(PlanJournalError::InvalidRecord(
            "plan length changed after sealing",
        ));
    }
    Ok(())
}

async fn blocking<T: Send + 'static>(
    read: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(read)
        .await
        .map_err(|error| PlanJournalError::Worker(error.to_string()))?
}

fn validate_header_position(offset: u64, ordinal: u64, records: u64, end: u64) -> Result<()> {
    if ordinal >= records {
        return Err(PlanJournalError::InvalidRecord(
            "plan position ordinal outside sealed records",
        ));
    }
    offset
        .checked_add(HEADER_BYTES)
        .filter(|start| *start <= end)
        .ok_or(PlanJournalError::InvalidRecord(
            "plan position outside sealed extent",
        ))?;
    Ok(())
}

fn parse_header(
    header: &[u8],
    offset: u64,
    ordinal: u64,
    records: u64,
    end: u64,
) -> Result<PlanRecordPosition> {
    let payload_start = offset + HEADER_BYTES;
    let payload_bytes = u32::from_be_bytes(
        header[..4]
            .try_into()
            .map_err(|_| PlanJournalError::InvalidRecord("invalid record length"))?,
    );
    if payload_bytes == 0 {
        return Err(PlanJournalError::EmptyRecord);
    }
    if payload_bytes as usize > MAX_RECORD_PAYLOAD {
        return Err(PlanJournalError::RecordTooLarge {
            actual: payload_bytes as usize,
            maximum: MAX_RECORD_PAYLOAD,
        });
    }
    if u64::from_be_bytes(
        header[4..12]
            .try_into()
            .map_err(|_| PlanJournalError::InvalidRecord("invalid ordinal"))?,
    ) != ordinal
    {
        return Err(PlanJournalError::InvalidRecord(
            "plan record ordinal changed",
        ));
    }
    let next = payload_start
        .checked_add(u64::from(payload_bytes))
        .filter(|next| *next <= end)
        .ok_or(PlanJournalError::InvalidRecord(
            "plan payload outside sealed extent",
        ))?;
    if (ordinal + 1 == records) != (next == end) {
        return Err(PlanJournalError::InvalidRecord(
            "plan record count differs from sealed extent",
        ));
    }
    Ok(PlanRecordPosition {
        offset,
        ordinal,
        payload_bytes,
        digest: header[12..]
            .try_into()
            .map_err(|_| PlanJournalError::InvalidRecord("invalid record checksum"))?,
    })
}

fn decode_record(position: PlanRecordPosition, payload: &[u8]) -> Result<PlanRecord> {
    if record_digest(
        position.offset,
        position.ordinal,
        position.payload_bytes,
        payload,
    ) != position.digest
    {
        return Err(PlanJournalError::InvalidRecord(
            "plan record payload changed",
        ));
    }
    let operation = decode_operation(payload)?;
    Ok(PlanRecord {
        position,
        operation,
    })
}

fn resident_slice(bytes: &[u8], offset: u64, len: usize) -> io::Result<&[u8]> {
    usize::try_from(offset)
        .ok()
        .and_then(|start| bytes.get(start..start.checked_add(len)?))
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated plan record"))
}

pub(super) fn read_exact_at(file: &File, mut bytes: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !bytes.is_empty() {
        #[cfg(unix)]
        let read = {
            use std::os::unix::fs::FileExt;
            file.read_at(bytes, offset)
        };
        #[cfg(windows)]
        let read = {
            use std::os::windows::fs::FileExt;
            file.seek_read(bytes, offset)
        };
        #[cfg(not(any(unix, windows)))]
        let read: io::Result<usize> = Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "positioned plan reads unsupported",
        ));
        match read {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated plan record",
                ))
            }
            Ok(count) => {
                offset = offset
                    .checked_add(count as u64)
                    .ok_or_else(|| io::Error::other("plan offset overflow"))?;
                bytes = &mut bytes[count..];
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
