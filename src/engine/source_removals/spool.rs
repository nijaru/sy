//! Bounded private completion records, not planner operations or SOURCE history.
use super::{RemovalCause, SourceDestinationProof};
use crate::endpoint::source_input::CopiedInput;
use crate::engine::domain::{Entry, EntryIdentity, EntryKind, RelativePath, Timestamp};
use crate::engine::native_path;
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Seek, SeekFrom, Write};

#[cfg(test)]
mod tests;

const MAX_RECORD_BYTES: usize = 1024 * 1024;
const HEADER_BYTES: u64 = 4 + 8 + 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Eligibility {
    Copied(CopiedInput),
    Existing {
        version: [u8; 32],
        content: [u8; 32],
        preservation: [u8; 32],
    },
    Link,
}

#[derive(Debug, Clone)]
pub(super) struct Record {
    pub source: Entry,
    pub destination: RelativePath,
    pub destination_identity: EntryIdentity,
    pub eligibility: Eligibility,
}

impl Record {
    pub fn version(&self) -> Option<EntryIdentity> {
        match &self.eligibility {
            Eligibility::Copied(input) => input.input.version.map(EntryIdentity::from_bytes),
            Eligibility::Existing { version, .. } => Some(EntryIdentity::from_bytes(*version)),
            Eligibility::Link => None,
        }
    }

    pub fn validate(&self) -> Result<(), RemovalCause> {
        super::validate_source(&self.source)?;
        match (&self.eligibility, self.source.kind) {
            (Eligibility::Copied(input), EntryKind::File)
                if input.input.version.is_some() && input.input.preservation.is_some() =>
            {
                Ok(())
            }
            (Eligibility::Existing { .. }, EntryKind::File)
            | (Eligibility::Link, EntryKind::Symlink) => Ok(()),
            _ => Err(RemovalCause::Invalid(
                "completion lacks the actual closed SOURCE input",
            )),
        }
    }

    pub fn proof(&self) -> SourceDestinationProof {
        match self.eligibility {
            Eligibility::Existing { .. } => SourceDestinationProof::Existing {
                source_path: self.source.path.clone(),
                path: self.destination.clone(),
                identity: self.destination_identity,
                own_source_effect: None,
            },
            _ => SourceDestinationProof::Published(crate::rooted_fs::PublishedEntryProof {
                path: self.destination.clone(),
                kind: self.source.kind,
                identity: self.destination_identity,
            }),
        }
    }
}

// Discovery fields stay discovery fields. Actual input evidence has its own
// encoding; it never replaces Entry.identity or masquerades as a planner op.
#[derive(Serialize, Deserialize)]
struct StoredRecord {
    source_path: Vec<u8>,
    kind: u8,
    size: u64,
    modified: (i64, u32),
    mode: Option<u32>,
    target: Option<Vec<u8>>,
    identity: [u8; 32],
    group: Option<[u8; 32]>,
    destination: Vec<u8>,
    destination_identity: [u8; 32],
    eligibility: Eligibility,
}

impl StoredRecord {
    fn encode(record: &Record) -> io::Result<Vec<u8>> {
        record.validate().map_err(invalid)?;
        let source = &record.source;
        let identity = source
            .identity
            .ok_or_else(|| invalid("missing SOURCE candidate identity"))?;
        let stored = Self {
            source_path: native_path::encode(source.path.as_path().as_os_str()),
            kind: match source.kind {
                EntryKind::File => 1,
                EntryKind::Symlink => 2,
                EntryKind::Directory => return Err(invalid("directory removal completion")),
            },
            size: source.size,
            modified: (source.modified.seconds(), source.modified.nanoseconds()),
            mode: source.unix_mode,
            target: source
                .symlink_target
                .as_ref()
                .map(|path| native_path::encode(path.as_os_str())),
            identity: *identity.as_bytes(),
            group: source.hardlink_group.map(|id| *id.as_bytes()),
            destination: native_path::encode(record.destination.as_path().as_os_str()),
            destination_identity: *record.destination_identity.as_bytes(),
            eligibility: record.eligibility,
        };
        let payload = postcard::to_allocvec(&stored).map_err(invalid)?;
        if payload.len() > MAX_RECORD_BYTES {
            return Err(invalid("removal completion is too large"));
        }
        Ok(payload)
    }

    fn decode(payload: &[u8]) -> io::Result<Record> {
        let (stored, remaining): (Self, _) = postcard::take_from_bytes(payload).map_err(invalid)?;
        if !remaining.is_empty() {
            return Err(invalid("trailing removal completion bytes"));
        }
        let record = Record {
            source: Entry {
                path: RelativePath::new(native_path::decode(&stored.source_path)?)
                    .map_err(invalid)?,
                kind: match stored.kind {
                    1 => EntryKind::File,
                    2 => EntryKind::Symlink,
                    _ => return Err(invalid("invalid removal entry kind")),
                },
                size: stored.size,
                modified: Timestamp::new(stored.modified.0, stored.modified.1).map_err(invalid)?,
                unix_mode: stored.mode,
                symlink_target: stored
                    .target
                    .map(|path| native_path::decode(&path))
                    .transpose()?,
                identity: Some(EntryIdentity::from_bytes(stored.identity)),
                hardlink_group: stored.group.map(EntryIdentity::from_bytes),
            },
            destination: RelativePath::new(native_path::decode(&stored.destination)?)
                .map_err(invalid)?,
            destination_identity: EntryIdentity::from_bytes(stored.destination_identity),
            eligibility: stored.eligibility,
        };
        record.validate().map_err(invalid)?;
        Ok(record)
    }
}

fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

pub(super) struct CompletionSpool {
    file: std::fs::File,
    count: u64,
    end: u64,
    next: u64,
    offset: u64,
    sealed: bool,
    healthy: bool,
}

impl CompletionSpool {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            file: tempfile::tempfile()?,
            count: 0,
            end: 0,
            next: 0,
            offset: 0,
            sealed: false,
            healthy: true,
        })
    }

    pub fn append(&mut self, record: &Record) -> io::Result<()> {
        if self.sealed || !self.healthy {
            return Err(invalid("completion spool is not writable"));
        }
        self.healthy = false;
        let payload = StoredRecord::encode(record)?;
        let length = u32::try_from(payload.len()).map_err(invalid)?;
        let end = self
            .end
            .checked_add(HEADER_BYTES)
            .and_then(|end| end.checked_add(u64::from(length)))
            .ok_or_else(|| invalid("completion length overflow"))?;
        let count = self
            .count
            .checked_add(1)
            .ok_or_else(|| invalid("completion count overflow"))?;
        self.file.seek(SeekFrom::Start(self.end))?;
        self.file.write_all(&length.to_le_bytes())?;
        self.file.write_all(&self.count.to_le_bytes())?;
        // Accidental scratch corruption is an error. This checksum is not a
        // grant, an authenticated history, or a source of removal authority.
        self.file.write_all(blake3::hash(&payload).as_bytes())?;
        self.file.write_all(&payload)?;
        self.count = count;
        self.end = end;
        self.healthy = true;
        Ok(())
    }

    pub fn seal(mut self) -> io::Result<Self> {
        if !self.healthy || self.sealed {
            return Err(invalid("incomplete completion spool"));
        }
        self.file.flush()?;
        if self.file.metadata()?.len() != self.end {
            return Err(invalid("completion spool length changed"));
        }
        self.sealed = true;
        self.rewind()?;
        Ok(self)
    }

    pub fn rewind(&mut self) -> io::Result<()> {
        if !self.sealed || !self.healthy {
            return Err(invalid("completion spool is not readable"));
        }
        self.next = 0;
        self.offset = 0;
        Ok(())
    }

    pub fn next(&mut self) -> io::Result<Option<Record>> {
        if !self.sealed || !self.healthy || self.file.metadata()?.len() != self.end {
            return Err(invalid("completion spool changed or is incomplete"));
        }
        if self.next == self.count {
            return if self.offset == self.end {
                Ok(None)
            } else {
                Err(invalid("completion count mismatch"))
            };
        }
        self.healthy = false;
        self.file.seek(SeekFrom::Start(self.offset))?;
        let mut length = [0; 4];
        let mut ordinal = [0; 8];
        let mut checksum = [0; 32];
        self.file.read_exact(&mut length)?;
        self.file.read_exact(&mut ordinal)?;
        self.file.read_exact(&mut checksum)?;
        let length = u32::from_le_bytes(length) as usize;
        if length == 0 || length > MAX_RECORD_BYTES || u64::from_le_bytes(ordinal) != self.next {
            return Err(invalid("invalid completion frame"));
        }
        let mut payload = vec![0; length];
        self.file.read_exact(&mut payload)?;
        if blake3::hash(&payload).as_bytes() != &checksum {
            return Err(invalid("completion checksum mismatch"));
        }
        let record = StoredRecord::decode(&payload)?;
        self.offset = self
            .offset
            .checked_add(HEADER_BYTES)
            .and_then(|start| start.checked_add(length as u64))
            .ok_or_else(|| invalid("completion offset overflow"))?;
        self.next += 1;
        self.healthy = true;
        Ok(Some(record))
    }
}
