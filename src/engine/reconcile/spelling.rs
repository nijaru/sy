//! A native lookup may join a source-only name to an originally scanned
//! destination-only dirent of the same parent. Replay uses the raw merge in
//! logical order, masking only OLD slots proved by that join.
use super::{
    BoxError, EngineError, EntryStream, Observer, OrderedInput, PlanningPhase, SpellingScope,
};
use crate::engine::discovery::{self, EntryCapture};
use crate::engine::domain::{Entry, RelativePath};
use crate::engine::namespace::{NamespaceQualification, SpellingLookup};
use crate::scratch_index::ScratchIndex;
use futures::StreamExt;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::pin::Pin;

#[cfg(test)]
mod tests;

const INDEX_BATCH: usize = 16;
const MAX_PAIRS: usize = 256;
const MAX_PAIR_PATH_BYTES: usize = 1024 * 1024;
const AMBIGUOUS: [u8; 48] = [0; 48];

type Replay = futures::stream::Peekable<EntryStream>;

pub(super) struct SpellingMatches {
    pairs: AliasPairs,
    // Evaluate the (possibly stateful) selector once in raw SOURCE order.
    unselected: Replay,
    // Native lookup found a slot already represented by an exact or alias pair.
    redundant: Replay,
}

#[derive(Default)]
struct AliasPairs {
    desired: HashMap<RelativePath, Entry>,
    old: HashSet<RelativePath>,
    pair_bytes: usize,
}

struct DestinationOnlyIndex {
    index: ScratchIndex<48>,
    entries: tempfile::SpooledTempFile,
    end: u64,
}

fn key(path: &RelativePath) -> [u8; 32] {
    *blake3::hash(path.as_path().as_os_str().as_encoded_bytes()).as_bytes()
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

type LookupResult = Result<(Entry, Option<SpellingLookup>), EngineError>;

fn lookup(
    qualification: &dyn NamespaceQualification,
    entry: Result<Entry, BoxError>,
) -> futures::future::BoxFuture<'_, LookupResult> {
    Box::pin(async move {
        let entry = entry.map_err(|source| EngineError::Spelling { source })?;
        let binding = qualification
            .lookup_tree_spelling(&entry.path)
            .await
            .map_err(|source| EngineError::Spelling {
                source: source.into(),
            })?;
        Ok((entry, binding))
    })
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
        spelling: SpellingScope<'_>,
        mut observe: Option<&mut Option<Observer>>,
        stop: &super::super::controller::PreflightStop,
        first: [Option<Entry>; 2],
        plan_in_scope: &mut impl FnMut(&Entry) -> bool,
    ) -> Result<Self, EngineError> {
        let mut src = EntryCapture::new();
        let mut dst = EntryCapture::new();
        let mut unselected = EntryCapture::new();
        let mut selected_only = EntryCapture::new();
        let mut retained_only = EntryCapture::new();
        let mut absent_directory: Option<RelativePath> = None;
        let mut batch = Vec::new();
        let mut index = None;
        let [mut s, mut d] = first;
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
                src.append(&entry).await.map_err(scratch)?;
                let protected = entry.is_protected();
                let selected = !protected && plan_in_scope(&entry);
                if !protected && !selected {
                    unselected
                        .append(&Entry::protected(entry.path.clone(), entry.kind))
                        .await
                        .map_err(scratch)?;
                }
                if order.is_lt()
                    && absent_directory
                        .as_ref()
                        .is_none_or(|absent| !entry.path.as_path().starts_with(absent.as_path()))
                {
                    if entry.is_directory() {
                        // No original entry has this exact parent prefix.
                        // Renaming directories is not supported, but a pruned
                        // directory still protects its aliased destination slot.
                        absent_directory = Some(entry.path.clone());
                    } else {
                        absent_directory = None;
                    }
                    if selected && !entry.is_directory() {
                        selected_only.append(&entry).await.map_err(scratch)?;
                    } else if !selected && spelling.protect_retained {
                        retained_only.append(&entry).await.map_err(scratch)?;
                    }
                }
                s = source.next().await?;
                if let (Some(Some(observe)), Some(entry)) = (observe.as_deref_mut(), &s) {
                    observe(PlanningPhase::SourceDiscovery, entry.path.as_path());
                }
            }
            if !order.is_lt() {
                let entry = d
                    .take()
                    .ok_or(EngineError::Invariant("missing destination spelling head"))?;
                dst.append(&entry).await.map_err(scratch)?;
                if order.is_gt() {
                    batch.push(entry);
                    if batch.len() == INDEX_BATCH {
                        index = index_batch(index, std::mem::take(&mut batch)).await?;
                    }
                }
                d = destination.next().await?;
                if let (Some(Some(observe)), Some(entry)) = (observe.as_deref_mut(), &d) {
                    observe(PlanningPhase::DestinationDiscovery, entry.path.as_path());
                }
            }
        }
        source.replay(src.seal().await.map_err(scratch)?);
        destination.replay(dst.seal().await.map_err(scratch)?);
        index = index_batch(index, batch).await?;
        let mut pairs = AliasPairs::default();
        let mut redundant = EntryCapture::new();
        pairs
            .join_aliases(
                stop.watch(selected_only.seal().await.map_err(scratch)?),
                spelling.qualification,
                &mut index,
                None,
            )
            .await?;
        // A nonselected SOURCE can keep an otherwise unclaimed slot from
        // deletion, but cannot veto a selected claimant or displace an exact pair.
        if spelling.protect_retained {
            pairs
                .join_aliases(
                    stop.watch(retained_only.seal().await.map_err(scratch)?),
                    spelling.qualification,
                    &mut index,
                    Some(&mut redundant),
                )
                .await?;
        }
        Ok(Self {
            pairs,
            unselected: stop
                .watch(unselected.seal().await.map_err(scratch)?)
                .peekable(),
            redundant: stop
                .watch(redundant.seal().await.map_err(scratch)?)
                .peekable(),
        })
    }

    pub(super) async fn source_in_scope(&mut self, source: &Entry) -> Result<bool, EngineError> {
        Ok(!take_replayed(&mut self.unselected, source).await?)
    }

    pub(super) async fn redundant_retention(
        &mut self,
        source: &Entry,
    ) -> Result<bool, EngineError> {
        take_replayed(&mut self.redundant, source).await
    }

    pub(super) fn paired_old(&mut self, source: &Entry) -> Option<Entry> {
        self.pairs.desired.remove(&source.path)
    }

    pub(super) fn suppress_old(&self, destination: &Entry) -> bool {
        self.pairs.old.contains(&destination.path)
    }
}

async fn take_replayed(replay: &mut Replay, source: &Entry) -> Result<bool, EngineError> {
    match Pin::new(&mut *replay).peek().await {
        None => Ok(false),
        Some(Err(_)) => Err(EngineError::Invariant(
            "cannot replay source spelling decisions",
        )),
        Some(Ok(entry)) => match entry.path.cmp(&source.path) {
            std::cmp::Ordering::Greater => Ok(false),
            std::cmp::Ordering::Equal => {
                replay.next().await;
                Ok(true)
            }
            std::cmp::Ordering::Less => Err(EngineError::Invariant(
                "source spelling decisions out of order",
            )),
        },
    }
}

impl AliasPairs {
    async fn join_aliases(
        &mut self,
        mut entries: EntryStream,
        qualification: &dyn NamespaceQualification,
        index: &mut Option<DestinationOnlyIndex>,
        mut redundant: Option<&mut EntryCapture>,
    ) -> Result<(), EngineError> {
        let window = qualification.spelling_lookup_window().get();
        let mut lookups = futures::stream::FuturesOrdered::new();
        let mut finished = false;
        loop {
            while !finished && lookups.len() < window {
                if let Some(entry) = entries.next().await {
                    lookups.push_back(lookup(qualification, entry));
                } else {
                    finished = true;
                }
            }
            let Some(observation) = lookups.next().await else {
                break;
            };
            let (entry, Some(binding)) = observation? else {
                continue;
            };
            if binding.observed == entry.path {
                // Only unmatched SOURCE entries reach native lookup here. An
                // exact hit cannot join to an original OLD observation.
                return Err(EngineError::LateDestinationEntry(entry.path));
            }
            if parent(&binding.observed) != parent(&entry.path) {
                return Err(unproven(&entry.path));
            }
            if let Some(redundant) = redundant.as_deref_mut() {
                if self.old.contains(&binding.observed) {
                    redundant.append(&entry).await.map_err(scratch)?;
                    continue;
                }
            }
            let old = if let Some(mut taken) = index.take() {
                let by_path = key(&binding.observed);
                let (returned, old) = tokio::task::spawn_blocking(move || {
                    let old = taken.read(by_path)?;
                    Ok::<_, io::Error>((taken, old))
                })
                .await
                .map_err(|e| scratch(io::Error::other(e)))?
                .map_err(scratch)?;
                *index = Some(returned);
                old
            } else {
                None
            };
            let Some(old) = old else {
                let Some(redundant) = redundant.as_deref_mut() else {
                    return Err(unproven(&entry.path));
                };
                // This slot is not in the destination-only set and cannot be
                // deleted. The retained SOURCE is not another output claimant.
                redundant.append(&entry).await.map_err(scratch)?;
                continue;
            };
            if old.path != binding.observed
                || (!old.is_protected() && old.identity != Some(binding.identity))
                || old.is_directory()
                || self.old.contains(&old.path)
            {
                return Err(unproven(&entry.path));
            }
            self.pair_bytes +=
                old.path.as_path().as_os_str().len() + entry.path.as_path().as_os_str().len();
            if self.old.len() >= MAX_PAIRS || self.pair_bytes > MAX_PAIR_PATH_BYTES {
                return Err(scratch(io::Error::other(format!(
                    "spelling proof budget exceeded at {}",
                    entry.path
                ))));
            }
            self.old.insert(old.path.clone());
            self.desired.insert(entry.path, old);
        }
        Ok(())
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
        let key = key(&entry.path);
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
