//! External merge sort for directory observations. Small directories never
//! serialize. Binary carries keep one sorted run per occupied size class.
use super::{Deferred, Observed, SyncError};
use std::ffi::OsStr;
#[cfg(unix)]
use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::AtomicBool;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum NameOrder {
    #[default]
    Raw,
    #[cfg(windows)]
    WindowsOrdinal,
    #[cfg(unix)]
    CaseInsensitive,
    #[cfg(target_os = "macos")]
    Canonical { ignore_case: bool },
}

impl NameOrder {
    pub(super) fn key(self, name: &OsStr) -> Vec<u8> {
        #[cfg(target_os = "macos")]
        if let Self::Canonical { ignore_case } = self {
            use unicode_normalization::UnicodeNormalization;
            if let Some(text) = name.to_str() {
                if !text.is_ascii() {
                    let normalized: String = text.nfd().collect();
                    return if ignore_case {
                        normalized.to_lowercase()
                    } else {
                        normalized
                    }
                    .into_bytes();
                }
            }
            if !ignore_case {
                return name.as_encoded_bytes().to_vec();
            }
        }
        match name.to_str() {
            Some(text) => text.to_lowercase().into_bytes(),
            None => name.as_encoded_bytes().to_ascii_lowercase(),
        }
    }

    pub(super) fn compare(self, a: &OsStr, b: &OsStr) -> std::cmp::Ordering {
        if self == Self::Raw || a == b {
            return a.cmp(b);
        }
        #[cfg(windows)]
        if self == Self::WindowsOrdinal {
            return super::windows::ordinal(a, b);
        }
        if a.as_encoded_bytes().is_ascii() && b.as_encoded_bytes().is_ascii() {
            #[cfg(target_os = "macos")]
            if self == (Self::Canonical { ignore_case: false }) {
                return a.cmp(b);
            }
            return a
                .as_encoded_bytes()
                .iter()
                .map(u8::to_ascii_lowercase)
                .cmp(b.as_encoded_bytes().iter().map(u8::to_ascii_lowercase));
        }
        self.key(a).cmp(&self.key(b))
    }
}

fn collision(name: &OsStr) -> SyncError {
    SyncError::at(Path::new(name), "names collide on destination filesystem")
}

const RUN_BYTES: usize = 4 * 1024 * 1024;
const RUN_ENTRIES: usize = 32768;
pub(crate) const WINDOW_ENTRIES: usize = 1024;

type Run = Deferred<Observed>;
type Stream = Box<super::deferred::Reader<Observed>>;

fn cost(entry: &Observed) -> usize {
    std::mem::size_of::<Observed>()
        + entry.name.capacity()
        + entry
            .xattrs
            .iter()
            .map(|(key, value)| {
                key.capacity()
                    + value.capacity()
                    + std::mem::size_of::<(std::ffi::OsString, Vec<u8>)>()
            })
            .sum::<usize>()
}

#[derive(Default)]
pub(super) struct Sorter {
    entries: Vec<Observed>,
    bytes: usize,
    runs: Vec<Option<Run>>,
    order: NameOrder,
}

impl Sorter {
    pub(super) fn push(
        &mut self,
        entry: Observed,
        cancelled: &AtomicBool,
    ) -> Result<(), SyncError> {
        self.bytes += cost(&entry);
        self.entries.push(entry);
        if self.entries.len() == RUN_ENTRIES || self.bytes >= RUN_BYTES {
            let mut run = self.sorted_run()?;
            for slot in &mut self.runs {
                match slot.take() {
                    Some(left) => run = merge(left, run, cancelled, self.order)?,
                    None => {
                        *slot = Some(run);
                        return Ok(());
                    }
                }
            }
            self.runs.push(Some(run));
        }
        Ok(())
    }

    fn sort(&mut self) -> Result<(), SyncError> {
        self.entries
            .sort_unstable_by(|a, b| self.order.compare(&a.name, &b.name));
        if self.order != NameOrder::Raw {
            for pair in self.entries.windows(2) {
                if self.order.compare(&pair[0].name, &pair[1].name).is_eq() {
                    return Err(collision(&pair[1].name));
                }
            }
        }
        Ok(())
    }

    fn sorted_run(&mut self) -> Result<Run, SyncError> {
        self.sort()?;
        let mut run = Run::new();
        for entry in self.entries.drain(..) {
            run.push(entry)?;
        }
        run.spill()?;
        self.bytes = 0;
        Ok(run)
    }

    pub(super) fn finish(mut self, cancelled: &AtomicBool) -> Result<Listing, SyncError> {
        if self.runs.is_empty() {
            self.sort()?;
            return Ok(Listing::memory(self.entries));
        }
        let mut tail = if self.entries.is_empty() {
            None
        } else {
            Some(self.sorted_run()?)
        };
        drop(self.entries);
        for run in self.runs.into_iter().flatten() {
            tail = Some(match tail {
                Some(right) => merge(run, right, cancelled, self.order)?,
                None => run,
            });
        }
        Listing::from_run(tail.unwrap(), cancelled)
    }
}

fn merge(
    mut a: Run,
    mut b: Run,
    cancelled: &AtomicBool,
    order: NameOrder,
) -> Result<Run, SyncError> {
    a.prepare(cancelled)?;
    b.prepare(cancelled)?;
    let mut left = a.drain().peekable();
    let mut right = b.drain().peekable();
    let mut out = Run::new();
    while let (Some(x), Some(y)) = (left.peek(), right.peek()) {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(SyncError::at(std::path::Path::new(""), "cancelled"));
        }
        let a = &x.as_ref().map_err(Clone::clone)?.name;
        let b = &y.as_ref().map_err(Clone::clone)?.name;
        let cmp = order.compare(a, b);
        if order != NameOrder::Raw && cmp.is_eq() {
            return Err(collision(b));
        }
        let first = cmp.is_le();
        out.push(if first { left.next() } else { right.next() }.unwrap()?)?;
    }
    for entry in left.chain(right) {
        out.push(entry?)?;
    }
    out.spill()?;
    Ok(out)
}

/// Already sorted by the sending endpoint. Check order across frame
/// boundaries instead of sorting again or retaining a set of names.
#[cfg(unix)]
pub(crate) struct OrderedListing {
    run: Run,
    last: Option<OsString>,
}

#[cfg(unix)]
impl OrderedListing {
    pub(crate) fn new() -> Self {
        Self {
            run: Run::new(),
            last: None,
        }
    }
    pub(crate) fn push(&mut self, rel: &Path, entry: Observed) -> Result<(), SyncError> {
        if self.last.as_ref().is_some_and(|last| last >= &entry.name) {
            return Err(SyncError::at(rel, "unordered or duplicate directory entry"));
        }
        self.last = Some(entry.name.clone());
        self.run.push(entry)
    }
    pub(crate) fn finish(
        self,
        rel: &Path,
        count: u64,
        cancelled: &AtomicBool,
    ) -> Result<Listing, SyncError> {
        if count == 0 || count != self.run.len() {
            return Err(SyncError::at(rel, "directory entry count mismatch"));
        }
        Listing::from_run(self.run, cancelled)
    }
}

/// A complete directory snapshot with a bounded lookahead window.
pub struct Listing {
    pub(crate) entries: Vec<Observed>,
    stream: Option<Stream>,
}

impl Listing {
    fn from_run(mut run: Run, cancelled: &AtomicBool) -> Result<Self, SyncError> {
        run.prepare(cancelled)?;
        Ok(Self {
            entries: Vec::new(),
            stream: Some(Box::new(run.drain())),
        })
    }

    pub(crate) fn memory(entries: Vec<Observed>) -> Self {
        Self {
            entries,
            stream: None,
        }
    }
    pub(crate) fn collect(self) -> Result<Vec<Observed>, SyncError> {
        match self.stream {
            Some(s) => s.collect(),
            None => Ok(self.entries),
        }
    }
    pub(super) fn sort_by_name(
        &mut self,
        order: NameOrder,
        cancelled: &AtomicBool,
    ) -> Result<(), SyncError> {
        let mut sorter = Sorter {
            order,
            ..Sorter::default()
        };
        for entry in self.entries.drain(..) {
            sorter.push(entry, cancelled)?;
        }
        if let Some(stream) = self.stream.take() {
            for entry in stream {
                sorter.push(entry?, cancelled)?;
            }
        }
        *self = sorter.finish(cancelled)?;
        Ok(())
    }

    pub(super) fn rewind(&mut self) -> Result<(), SyncError> {
        if let Some(reader) = &mut self.stream {
            reader.rewind()?;
            self.entries = Vec::new();
        }
        Ok(())
    }

    pub(crate) fn spilled(&self) -> bool {
        self.stream.is_some()
    }
    pub(crate) fn refill(&mut self, index: &mut usize) -> Result<(), SyncError> {
        if *index < self.entries.len() {
            return Ok(());
        }
        let Some(stream) = &mut self.stream else {
            return Ok(());
        };
        self.entries.clear();
        *index = 0;
        let mut bytes = 0;
        for item in stream.take(WINDOW_ENTRIES) {
            let entry = item?;
            bytes += cost(&entry);
            self.entries.push(entry);
            if bytes >= 512 * 1024 {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::engine::Kind;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn merge_interleaved_runs_and_partial_tail_in_raw_name_order() {
        let cancelled = AtomicBool::new(false);
        let mut sorter = Sorter::default();
        // Long attributes force several runs without creating a wide tree.
        const COUNT: usize = 4099;
        for i in 0..COUNT {
            let n = (i * 73) % COUNT;
            let mut name = vec![0xff];
            name.extend_from_slice(format!("{n:04}").as_bytes());
            sorter
                .push(
                    Observed {
                        name: OsString::from_vec(name),
                        kind: Kind::File,
                        size: n as u64,
                        modified_seconds: 0,
                        modified_nanoseconds: 0,
                        mode: 0o644,
                        nlink: 1,
                        xattrs: vec![("user.a".into(), vec![n as u8; 3072])],
                        identity: None,
                    },
                    &cancelled,
                )
                .unwrap();
        }
        let mut listing = sorter.finish(&cancelled).unwrap();
        assert!(listing.spilled());
        // A deletion precheck can stop in the middle of a source window.
        listing.refill(&mut 0).unwrap();
        assert!(!listing.entries.is_empty());
        listing.rewind().unwrap();
        let mut index = 0;
        for n in 0..COUNT {
            listing.refill(&mut index).unwrap();
            let entry = &listing.entries[index];
            assert_eq!(entry.size, n as u64);
            assert_eq!(entry.xattrs[0].1[0], n as u8);
            index += 1;
        }
        listing.refill(&mut index).unwrap();
        assert!(listing.entries.is_empty());
    }
}
