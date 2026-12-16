//! External merge sort for directory observations. Small directories never
//! serialize. Binary carries keep one sorted run per occupied size class.
use super::{Deferred, Observed, SyncError};
use std::sync::atomic::AtomicBool;

const RUN_BYTES: usize = 4 * 1024 * 1024;
const RUN_ENTRIES: usize = 32768;

type Run = Deferred<Observed>;
type Stream = Box<dyn Iterator<Item = Result<Observed, SyncError>>>;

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
                    Some(left) => run = merge(left, run, cancelled)?,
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

    fn sorted_run(&mut self) -> Result<Run, SyncError> {
        self.entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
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
            self.entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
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
                Some(right) => merge(run, right, cancelled)?,
                None => run,
            });
        }
        let mut run = tail.unwrap();
        run.prepare(cancelled)?;
        Ok(Listing {
            entries: Vec::new(),
            stream: Some(Box::new(run.drain())),
        })
    }
}

fn merge(mut a: Run, mut b: Run, cancelled: &AtomicBool) -> Result<Run, SyncError> {
    a.prepare(cancelled)?;
    b.prepare(cancelled)?;
    let mut left = a.drain().peekable();
    let mut right = b.drain().peekable();
    let mut out = Run::new();
    while let (Some(x), Some(y)) = (left.peek(), right.peek()) {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(SyncError::at(std::path::Path::new(""), "cancelled"));
        }
        let first =
            x.as_ref().map_err(Clone::clone)?.name <= y.as_ref().map_err(Clone::clone)?.name;
        out.push(if first { left.next() } else { right.next() }.unwrap()?)?;
    }
    for entry in left.chain(right) {
        out.push(entry?)?;
    }
    out.spill()?;
    Ok(out)
}

/// A complete directory snapshot with a bounded lookahead window.
pub struct Listing {
    pub(super) entries: Vec<Observed>,
    stream: Option<Stream>,
}

impl Listing {
    pub(super) fn memory(entries: Vec<Observed>) -> Self {
        Self {
            entries,
            stream: None,
        }
    }
    pub(super) fn collect(self) -> Result<Vec<Observed>, SyncError> {
        match self.stream {
            Some(s) => s.collect(),
            None => Ok(self.entries),
        }
    }
    pub(super) fn spilled(&self) -> bool {
        self.stream.is_some()
    }
    pub(super) fn refill(&mut self, index: &mut usize) -> Result<(), SyncError> {
        if *index < self.entries.len() {
            return Ok(());
        }
        let Some(stream) = &mut self.stream else {
            return Ok(());
        };
        self.entries.clear();
        *index = 0;
        let mut bytes = 0;
        for item in stream.take(1024) {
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

#[cfg(test)]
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
