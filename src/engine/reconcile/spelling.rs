//! A native lookup may join a source-only name to an originally scanned
//! destination-only dirent of the same parent. Replay uses the raw merge in
//! logical order, masking only OLD slots proved by that join.
use super::{EngineError, Observer, OrderedInput, PlanningPhase};
use crate::engine::discovery::{self, EntryCapture};
use crate::engine::domain::{Entry, EntryIdentity, RelativePath};
use crate::engine::namespace::NamespaceQualification;
use crate::scratch_index::ScratchIndex;
use futures::StreamExt;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

#[cfg(test)]
mod tests;

const INDEX_BATCH: usize = 16;
const MAX_PAIRS: usize = 256;
const MAX_PAIRS_PER_PARENT: u8 = 16;
const MAX_PAIR_PATH_BYTES: usize = 1024 * 1024;
const AMBIGUOUS: [u8; 48] = [0; 48];

#[derive(Default)]
pub(super) struct SpellingMatches {
    desired: HashMap<RelativePath, Entry>,
    old: HashSet<RelativePath>,
}

struct DestinationOnlyIndex {
    index: ScratchIndex<48>,
    entries: tempfile::SpooledTempFile,
    end: u64,
}

fn key(parent: &Path, identity: EntryIdentity) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(identity.as_bytes());
    hash.update(parent.as_os_str().as_encoded_bytes());
    *hash.finalize().as_bytes()
}

fn parent(path: &RelativePath) -> &Path {
    path.as_path()
        .parent()
        .expect("relative path has a basename")
}

fn scratch(error: io::Error) -> EngineError {
    EngineError::Spelling {
        source: error.into(),
    }
}

fn unproven(path: &RelativePath) -> EngineError {
    scratch(io::Error::other(format!(
        "cannot prove a unique original destination spelling for {path}"
    )))
}

impl SpellingMatches {
    pub(super) async fn prepare(
        source: &mut OrderedInput,
        destination: &mut OrderedInput,
        qualification: &dyn NamespaceQualification,
        observe: &mut Option<Observer>,
        watch: impl FnOnce(super::EntryStream) -> super::EntryStream,
    ) -> Result<Option<Self>, EngineError> {
        let mut src = EntryCapture::new();
        let mut dst = EntryCapture::new();
        let mut unmatched = EntryCapture::new();
        let mut batch = Vec::new();
        let mut index = None;
        let mut d = destination.next().await?;
        if d.is_none() {
            // No captured OLD can participate. Do not make another copy of
            // an already captured remote source on a first sync.
            source
                .stream
                .capture(|entry| {
                    if let Some(observe) = observe {
                        observe(PlanningPhase::SourceDiscovery, entry.path.as_path());
                    }
                })
                .await
                .map_err(|source| EngineError::Endpoint {
                    side: super::Side::Source,
                    source,
                })?;
            return Ok(None);
        }
        let mut s = source.next().await?;
        // No index writes or native alias lookups for the common exact pairs.
        while s.is_some() || d.is_some() {
            let order = match (&s, &d) {
                (Some(s), Some(d)) => s.path.cmp(&d.path),
                (Some(_), None) => std::cmp::Ordering::Less,
                _ => std::cmp::Ordering::Greater,
            };
            if !order.is_gt() {
                let entry = s
                    .take()
                    .ok_or(EngineError::Invariant("missing source spelling head"))?;
                if let Some(observe) = observe {
                    observe(PlanningPhase::SourceDiscovery, entry.path.as_path());
                }
                src.append(&entry).await.map_err(scratch)?;
                if order.is_lt() {
                    unmatched.append(&entry).await.map_err(scratch)?;
                }
                s = source.next().await?;
            }
            if !order.is_lt() {
                let entry = d
                    .take()
                    .ok_or(EngineError::Invariant("missing destination spelling head"))?;
                if let Some(observe) = observe {
                    observe(PlanningPhase::DestinationDiscovery, entry.path.as_path());
                }
                // A crash between hops leaves user data here, not disposable staging.
                if entry
                    .path
                    .as_path()
                    .file_name()
                    .is_some_and(crate::engine::namespace::is_respell_recovery)
                {
                    return Err(scratch(io::Error::other(format!(
                        "destination contains a possible respelling recovery file: {}; inspect it before retrying",
                        entry.path
                    ))));
                }
                dst.append(&entry).await.map_err(scratch)?;
                if order.is_gt() && entry.identity.is_some() && !entry.is_protected() {
                    batch.push(entry);
                    if batch.len() == INDEX_BATCH {
                        index = index_batch(index, std::mem::take(&mut batch)).await?;
                    }
                }
                d = destination.next().await?;
            }
        }
        source.replay(src.seal().await.map_err(scratch)?);
        destination.replay(dst.seal().await.map_err(scratch)?);
        let mut unmatched = watch(unmatched.seal().await.map_err(scratch)?);
        index = index_batch(index, batch).await?;
        let mut pairs = Self::default();
        let mut pair_bytes = 0;
        let mut parent_counts = HashMap::<Option<RelativePath>, u8>::new();
        let mut absent_directory: Option<RelativePath> = None;
        while let Some(entry) = unmatched.next().await {
            let entry = entry.map_err(|source| EngineError::Spelling { source })?;
            if let Some(absent) = &absent_directory {
                if entry.path.as_path().starts_with(absent.as_path()) {
                    continue;
                }
                absent_directory = None;
            }
            let Some(identity) = qualification
                .lookup_tree_spelling(&entry.path)
                .await
                .map_err(|source| EngineError::Spelling {
                    source: source.into(),
                })?
            else {
                if entry.is_directory() {
                    // A source-only directory with no native slot cannot have
                    // original destination bindings beneath it.
                    absent_directory = Some(entry.path);
                }
                continue;
            };
            let by_identity = key(parent(&entry.path), identity);
            let mut taken = index.take().ok_or_else(|| unproven(&entry.path))?;
            let (returned, old) = tokio::task::spawn_blocking(move || {
                let old = taken.read(by_identity)?;
                Ok::<_, io::Error>((taken, old))
            })
            .await
            .map_err(|e| scratch(io::Error::other(e)))?
            .map_err(scratch)?;
            index = Some(returned);
            let old = old.ok_or_else(|| unproven(&entry.path))?;
            if old.identity != Some(identity)
                || old.path == entry.path
                || parent(&old.path) != parent(&entry.path)
                || pairs.old.contains(&old.path)
            {
                return Err(unproven(&entry.path));
            }
            let in_parent = parent_counts.entry(entry.path.parent()).or_default();
            pair_bytes +=
                old.path.as_path().as_os_str().len() + entry.path.as_path().as_os_str().len();
            if pairs.old.len() >= MAX_PAIRS
                || *in_parent >= MAX_PAIRS_PER_PARENT
                || pair_bytes > MAX_PAIR_PATH_BYTES
            {
                return Err(scratch(io::Error::other(format!(
                    "spelling proof budget exceeded at {}",
                    entry.path
                ))));
            }
            *in_parent += 1;
            qualification
                .prove_tree_spelling(&old, &entry.path)
                .await
                .map_err(|source| EngineError::Spelling {
                    source: source.into(),
                })?;
            pairs.old.insert(old.path.clone());
            pairs.desired.insert(entry.path, old);
        }
        Ok((!pairs.old.is_empty()).then_some(pairs))
    }

    pub(super) fn paired_old(&mut self, source: &Entry) -> Option<Entry> {
        self.desired.remove(&source.path)
    }

    pub(super) fn suppress_old(&self, destination: &Entry) -> bool {
        self.old.contains(&destination.path)
    }
}

async fn index_batch(
    index: Option<DestinationOnlyIndex>,
    batch: Vec<Entry>,
) -> Result<Option<DestinationOnlyIndex>, EngineError> {
    if batch.is_empty() {
        return Ok(index);
    }
    tokio::task::spawn_blocking(move || {
        let mut index = match index {
            Some(index) => index,
            None => DestinationOnlyIndex::new()?,
        };
        for entry in batch {
            index.insert(&entry)?;
        }
        Ok(Some(index))
    })
    .await
    .map_err(|e| scratch(io::Error::other(e)))?
    .map_err(scratch)
}

impl DestinationOnlyIndex {
    fn new() -> io::Result<Self> {
        #[allow(unused_mut)]
        let mut index = ScratchIndex::new()?;
        #[cfg(any(unix, test))]
        index.buffer_small_index()?;
        Ok(Self {
            index,
            entries: tempfile::spooled_tempfile(1024 * 1024),
            end: 0,
        })
    }

    fn insert(&mut self, entry: &Entry) -> io::Result<()> {
        let identity = entry
            .identity
            .ok_or_else(|| io::Error::other("missing destination-only identity"))?;
        let key = key(parent(&entry.path), identity);
        if self.index.get_bytes(key)?.is_some() {
            return self.index.set_bytes(key, AMBIGUOUS);
        }
        let bytes = discovery::encode(entry)?;
        if bytes.len() > discovery::MAX_RECORD_BYTES {
            return Err(io::Error::other("spelling index record exceeds limit"));
        }
        self.entries.write_all(&bytes)?;
        let mut locator = [0; 48];
        locator[..8].copy_from_slice(&self.end.to_le_bytes());
        locator[8..16].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
        locator[16..].copy_from_slice(blake3::hash(&bytes).as_bytes());
        self.end = self
            .end
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| io::Error::other("spelling index extent overflow"))?;
        self.index.set_bytes(key, locator)
    }

    fn read(&mut self, key: [u8; 32]) -> io::Result<Option<Entry>> {
        let Some(locator) = self.index.get_bytes(key)?.filter(|loc| *loc != AMBIGUOUS) else {
            return Ok(None);
        };
        let error = || io::Error::other("invalid spelling index record");
        let offset = u64::from_le_bytes(locator[..8].try_into().map_err(|_| error())?);
        let len = u64::from_le_bytes(locator[8..16].try_into().map_err(|_| error())?);
        if len == 0
            || len > discovery::MAX_RECORD_BYTES as u64
            || offset.checked_add(len).is_none_or(|end| end > self.end)
        {
            return Err(error());
        }
        let mut bytes = vec![0; len as usize];
        self.entries.seek(SeekFrom::Start(offset))?;
        self.entries.read_exact(&mut bytes)?;
        if blake3::hash(&bytes).as_bytes() != &locator[16..] {
            return Err(error());
        }
        discovery::decode(&bytes).map(Some)
    }
}
