//! Bounded, ordered no-follow stat prefetch. Only the coordinator traverses or
//! emits. Inactive ancestors retain neither batches nor directory descriptors.
use super::scan_sort::{NameReader, RunCursor, SortBudget};
use std::collections::VecDeque;
use std::ffi::{CString, OsString};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::ffi::OsStrExt;
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;

// Independent of tree width/depth. Also capped by a fraction of SortBudget;
// tiny budgets never create a pool. At most four jobs and 64 stats are live.
const MAX_WORKERS: usize = 4;
const MAX_BATCH: usize = 64;
const MIN_BYTES: usize = 256 * 1024;
const MIN_RECORDS: usize = 256;

type Observation = (OsString, io::Result<libc::stat>);
type Prefetched = (OsString, Option<io::Result<libc::stat>>);
struct Job {
    directory: Arc<File>,
    names: Vec<OsString>,
}
struct Worker {
    jobs: Option<mpsc::SyncSender<Job>>,
    results: mpsc::Receiver<Vec<Observation>>,
    thread: Option<JoinHandle<()>>,
}
struct Pool {
    workers: Vec<Worker>,
}
impl Pool {
    fn new(count: usize) -> io::Result<Self> {
        let mut pool = Self {
            workers: Vec::new(),
        };
        for _ in 0..count {
            let (jobs, receiver) = mpsc::sync_channel::<Job>(1);
            let (results, output) = mpsc::sync_channel(1);
            let thread = std::thread::Builder::new()
                .name("sy-scan-stat".into())
                .stack_size(256 * 1024)
                .spawn(move || {
                    while let Ok(job) = receiver.recv() {
                        let observed = job
                            .names
                            .into_iter()
                            .map(|name| {
                                let result = lstat(&job.directory, &name);
                                (name, result)
                            })
                            .collect();
                        // Release the directory before returning the completed batch.
                        drop(job.directory);
                        if results.send(observed).is_err() {
                            break;
                        }
                    }
                })?;
            pool.workers.push(Worker {
                jobs: Some(jobs),
                results: output,
                thread: Some(thread),
            });
        }
        Ok(pool)
    }

    fn stat(&self, directory: &impl AsFd, names: Vec<OsString>) -> io::Result<Vec<Observation>> {
        let directory = Arc::new(File::from(directory.as_fd().try_clone_to_owned()?));
        let count = names.len().min(self.workers.len());
        let chunk = names.len().div_ceil(count);
        let mut names = names.into_iter();
        let mut admitted = 0;
        for worker in &self.workers[..count] {
            let batch: Vec<_> = names.by_ref().take(chunk).collect();
            if batch.is_empty() {
                break;
            }
            worker
                .jobs
                .as_ref()
                .ok_or_else(worker_failed)?
                .send(Job {
                    directory: Arc::clone(&directory),
                    names: batch,
                })
                .map_err(|_| worker_failed())?;
            admitted += 1;
        }
        let mut observed = Vec::new();
        // Receive in admission order, independently of worker completion order.
        for worker in &self.workers[..admitted] {
            observed.extend(worker.results.recv().map_err(|_| worker_failed())?);
        }
        Ok(observed)
    }
}
impl Drop for Pool {
    fn drop(&mut self) {
        // No work is detached, including partial startup, error, receiver drop,
        // and unwinding. Each worker has at most one bounded result, so joining
        // cannot block on a full result queue even after coordinator failure.
        for worker in &mut self.workers {
            worker.jobs.take();
        }
        for worker in &mut self.workers {
            if let Some(thread) = worker.thread.take() {
                let _ = thread.join();
            }
        }
    }
}
fn worker_failed() -> io::Error {
    io::Error::other("directory stat worker failed")
}

fn lstat(directory: &File, name: &OsString) -> io::Result<libc::stat> {
    let name = CString::new(name.as_bytes()).map_err(io::Error::other)?;
    let mut stat = std::mem::MaybeUninit::uninit();
    // SAFETY: directory and name are held; stat is an appropriately sized out
    // buffer. AT_SYMLINK_NOFOLLOW inspects the named leaf, never its target.
    if unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful fstatat initialized the entire stat output.
    Ok(unsafe { stat.assume_init() })
}

pub(crate) struct Prefetch {
    concurrency: usize,
    bytes: usize,
    pending: VecDeque<(Prefetched, RunCursor)>,
    emitted: Option<RunCursor>,
    pool: Option<Pool>,
}
impl Prefetch {
    pub(crate) fn new(budget: SortBudget, eligible: bool) -> Self {
        let concurrency = if eligible && budget.bytes >= MIN_BYTES && budget.records >= MIN_RECORDS
        {
            crate::resource::ProcessProfile::current().file_window(
                std::thread::available_parallelism()
                    .map_or(1, usize::from)
                    .min(MAX_WORKERS),
            )
        } else {
            1
        };
        Self {
            concurrency,
            bytes: budget.bytes / 8,
            pending: VecDeque::new(),
            emitted: None,
            pool: None,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.pending.clear();
        self.emitted = None;
    }

    pub(crate) fn cursor(&self, names: &NameReader) -> RunCursor {
        self.emitted.unwrap_or_else(|| names.cursor())
    }

    pub(crate) fn next(
        &mut self,
        names: &mut NameReader,
        directory: &impl AsFd,
        eligible: bool,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Option<Prefetched>> {
        if let Some(((name, stat), cursor)) = self.pending.pop_front() {
            self.emitted = Some(cursor);
            return Ok(Some((name, stat)));
        }
        self.emitted = None;
        if !eligible || self.concurrency == 1 {
            return names.next().map(|name| name.map(|name| (name, None)));
        }
        let mut batch = Vec::new();
        let mut cursors = Vec::new();
        let mut bytes = 0;
        while batch.len() < MAX_BATCH && bytes < self.bytes && !cancelled() {
            let Some(name) = names.next()? else {
                break;
            };
            bytes += name.as_bytes().len() + std::mem::size_of::<Observation>();
            batch.push(name);
            cursors.push(names.cursor());
        }
        if batch.is_empty() {
            return Ok(None);
        }
        // Thread setup and rendezvous cost more than a few sequential stats.
        if batch.len() < 32 {
            self.pending
                .extend(batch.into_iter().map(|name| (name, None)).zip(cursors));
        } else {
            if self.pool.is_none() {
                self.pool = Some(Pool::new(self.concurrency)?);
            }
            let mut observed = self
                .pool
                .as_ref()
                .ok_or_else(worker_failed)?
                .stat(directory, batch)?;
            // A later sibling's error must not disappear when descending into
            // an earlier directory discards unused prefetch. Fail this scan
            // before admitting descent; the coordinator supplies path context.
            if let Some(index) = observed.iter().position(|(_, stat)| stat.is_err()) {
                let (name, stat) = observed.swap_remove(index);
                return Ok(Some((name, Some(stat))));
            }
            self.pending.extend(
                observed
                    .into_iter()
                    .map(|(name, stat)| (name, Some(stat)))
                    .zip(cursors),
            );
        }
        let ((name, stat), cursor) = self.pending.pop_front().ok_or_else(worker_failed)?;
        self.emitted = Some(cursor);
        Ok(Some((name, stat)))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn tree(root: &std::path::Path) {
        for directory in [
            "a",
            "a/f020-sub",
            "a/f020-sub/deep",
            "b",
            "c",
            "empty",
            ".git",
        ] {
            std::fs::create_dir_all(root.join(directory)).unwrap();
        }
        for directory in ["a", "a/f020-sub", "b", "c"] {
            for index in (0..145).rev() {
                std::fs::write(root.join(directory).join(format!("f{index:03}")), b"scan").unwrap();
            }
        }
        std::fs::write(root.join("a.ext"), b"prefix").unwrap();
        std::fs::write(root.join(".git/hidden"), b"git").unwrap();
        std::fs::write(root.join(".gitignore"), b"b/\n**/f010\n").unwrap();
        std::os::unix::fs::symlink("../b", root.join("a/link")).unwrap();
        std::os::unix::fs::symlink("missing", root.join("dangling")).unwrap();
    }

    #[test]
    fn pool_orders_errors_and_joins_after_abandoned_results() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("present"), b"yes").unwrap();
        let directory = File::open(root.path()).unwrap();
        let pool = Pool::new(4).unwrap();
        let results = pool
            .stat(&directory, vec!["missing".into(), "present".into()])
            .unwrap();
        assert_eq!(results[0].0, "missing");
        assert_eq!(
            results[0].1.as_ref().unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(results[1].1.is_ok());
        // Admission followed by coordinator cancellation: do not consume any
        // result. Pool::drop must close admission and join every handle.
        let directory = Arc::new(directory);
        let weak = Arc::downgrade(&directory);
        for worker in &pool.workers {
            worker
                .jobs
                .as_ref()
                .unwrap()
                .send(Job {
                    directory: Arc::clone(&directory),
                    names: vec!["present".into(); MAX_BATCH],
                })
                .unwrap();
        }
        drop(directory);
        drop(pool);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn bounded_batches_resume_at_last_emitted_cursor() {
        let root = tempfile::tempdir().unwrap();
        let mut spool = super::super::scan_sort::NameSpool::new(SortBudget::default()).unwrap();
        let names: Vec<_> = (0..180)
            .map(|index| OsString::from(format!("f{index:03}")))
            .collect();
        for name in &names {
            std::fs::write(root.path().join(name), b"x").unwrap();
        }
        let run = spool
            .sort(names.clone().into_iter().map(Ok), || false)
            .unwrap();
        let directory = File::open(root.path()).unwrap();
        let mut reader = spool.open(run).unwrap();
        let mut prefetch = Prefetch::new(SortBudget::default(), true);
        prefetch.concurrency = 4; // Exercise workers even on one-CPU CI.
        let first = prefetch
            .next(&mut reader, &directory, true, || false)
            .unwrap()
            .unwrap();
        assert_eq!(first.0, names[0]);
        let resume = prefetch.cursor(&reader);
        assert!(prefetch.pending.len() < MAX_BATCH);
        prefetch.reset();
        let mut resumed = spool.open(resume).unwrap();
        assert_eq!(resumed.next().unwrap().unwrap(), names[1]);
        for expected in &names[2..] {
            assert_eq!(resumed.next().unwrap().as_ref(), Some(expected));
        }
        assert!(resumed.next().unwrap().is_none());
        let tiny = Prefetch::new(
            SortBudget {
                bytes: 90,
                records: 3,
                fan_in: 2,
            },
            true,
        );
        assert_eq!(tiny.concurrency, 1);
    }
}

#[cfg(test)]
mod error_tests {
    use super::*;

    #[test]
    fn later_sibling_stat_error_cannot_be_discarded_by_descent() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("a-directory")).unwrap();
        let mut names = vec![OsString::from("a-directory")];
        for index in 0..40 {
            let name = OsString::from(format!("f{index:03}"));
            std::fs::write(root.path().join(&name), b"leaf").unwrap();
            names.push(name);
        }
        names.push("z-missing".into());
        let mut spool = super::super::scan_sort::NameSpool::new(SortBudget::default()).unwrap();
        let run = spool.sort(names.into_iter().map(Ok), || false).unwrap();
        let mut names = spool.open(run).unwrap();
        let directory = File::open(root.path()).unwrap();
        let mut prefetch = Prefetch::new(SortBudget::default(), true);
        prefetch.concurrency = 4;
        let (name, stat) = prefetch
            .next(&mut names, &directory, true, || false)
            .unwrap()
            .unwrap();
        assert_eq!(name, "z-missing");
        assert_eq!(stat.unwrap().unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(prefetch.pending.is_empty());
    }
}
