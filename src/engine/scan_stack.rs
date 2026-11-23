//! Bounded scan continuations. Shallow walks keep frames in memory; deep walks
//! spill to one scratch FD. Counts, depth and checksums
//! detect incomplete or corrupt records, not hostile rewrites of scan history.
use super::{invalid, Health, RunCursor};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

const PAYLOAD_BYTES: usize = 10 * 8;
const RECORD_BYTES: usize = PAYLOAD_BYTES + 32;
const RESIDENT_FRAMES: usize = 64;

#[derive(Clone, Copy)]
pub(crate) struct Frame {
    pub run: RunCursor,
    pub device: u64,
    pub inode: u64,
}

enum Storage {
    Resident(Vec<Frame>),
    Disk(File),
}

pub(crate) struct Stack {
    storage: Storage,
    count: usize,
    health: Health,
}

fn offset(depth: usize) -> io::Result<u64> {
    u64::try_from(depth)
        .map_err(|_| invalid())?
        .checked_mul(RECORD_BYTES as u64)
        .ok_or_else(invalid)
}

fn checksum(payload: &[u8]) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(b"sy/scan-continuation/v1\0");
    hash.update(payload);
    *hash.finalize().as_bytes()
}

impl Stack {
    pub fn new(health: Health) -> io::Result<Self> {
        health.check()?;
        Ok(Self {
            storage: Storage::Resident(Vec::new()),
            count: 0,
            health,
        })
    }

    fn check_extent(&self) -> io::Result<()> {
        let valid = match &self.storage {
            Storage::Resident(frames) => frames.len() == self.count,
            Storage::Disk(file) => file.metadata()?.len() == offset(self.count)?,
        };
        if !valid {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn write(&mut self, depth: usize, frame: Frame) -> io::Result<()> {
        self.health.check()?;
        let result = (|| {
            if depth > self.count
                || (depth < self.count && depth.checked_add(1) != Some(self.count))
            {
                return Err(invalid());
            }
            let count = self.count.max(depth.checked_add(1).ok_or_else(invalid)?);
            offset(count)?;
            if depth < self.count {
                // A normal cursor update must not repair a damaged old frame.
                self.read(depth)?;
            } else {
                self.check_extent()?;
            }
            if count > RESIDENT_FRAMES {
                self.spill()?;
            }
            match &mut self.storage {
                Storage::Resident(frames) => {
                    if depth == frames.len() {
                        frames.push(frame);
                    } else {
                        frames[depth] = frame;
                    }
                }
                Storage::Disk(file) => {
                    file.seek(SeekFrom::Start(offset(depth)?))?;
                    file.write_all(&encode(depth, frame)?)?;
                }
            }
            self.count = count;
            Ok(())
        })();
        self.health.finish(result)
    }

    fn spill(&mut self) -> io::Result<()> {
        if let Storage::Resident(frames) = &self.storage {
            let mut file = tempfile::tempfile()?;
            for (depth, &frame) in frames.iter().enumerate() {
                file.write_all(&encode(depth, frame)?)?;
            }
            self.storage = Storage::Disk(file);
        }
        Ok(())
    }

    #[cfg(test)]
    fn file(&mut self) -> &mut File {
        let Storage::Disk(file) = &mut self.storage else {
            panic!("test requires disk storage")
        };
        file
    }
}

fn encode(depth: usize, frame: Frame) -> io::Result<[u8; RECORD_BYTES]> {
    let mut values = [0; 10];
    values[0] = u64::try_from(depth).map_err(|_| invalid())?;
    values[1..8].copy_from_slice(&frame.run.values());
    values[8] = frame.device;
    values[9] = frame.inode;
    let mut bytes = [0; RECORD_BYTES];
    for (slot, value) in bytes[..PAYLOAD_BYTES]
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(values)
    {
        *slot = value.to_le_bytes();
    }
    let digest = checksum(&bytes[..PAYLOAD_BYTES]);
    bytes[PAYLOAD_BYTES..].copy_from_slice(&digest);
    Ok(bytes)
}

impl Stack {
    pub fn read(&mut self, depth: usize) -> io::Result<Frame> {
        self.health.check()?;
        let result = (|| {
            if depth >= self.count {
                return Err(invalid());
            }
            self.check_extent()?;
            let file = match &mut self.storage {
                Storage::Resident(frames) => return Ok(frames[depth]),
                Storage::Disk(file) => file,
            };
            file.seek(SeekFrom::Start(offset(depth)?))?;
            let mut bytes = [0; RECORD_BYTES];
            file.read_exact(&mut bytes)?;
            if checksum(&bytes[..PAYLOAD_BYTES]) != bytes[PAYLOAD_BYTES..] {
                return Err(invalid());
            }
            let mut values = [0; 10];
            for (slot, value) in bytes[..PAYLOAD_BYTES]
                .as_chunks::<8>()
                .0
                .iter()
                .zip(&mut values)
            {
                *value = u64::from_le_bytes(*slot);
            }
            if values[0] != u64::try_from(depth).map_err(|_| invalid())? {
                return Err(invalid());
            }
            Ok(Frame {
                run: RunCursor::from_values(values[1..8].try_into().map_err(|_| invalid())?),
                device: values[8],
                inode: values[9],
            })
        })();
        self.health.finish(result)
    }

    pub fn truncate(&mut self, frames: usize) -> io::Result<()> {
        self.health.check()?;
        let result = (|| {
            if frames == 0 || frames > self.count {
                return Err(invalid());
            }
            self.read(frames - 1)?;
            match &mut self.storage {
                Storage::Resident(resident) => resident.truncate(frames),
                Storage::Disk(file) => file.set_len(offset(frames)?)?,
            }
            self.count = frames;
            Ok(())
        })();
        self.health.finish(result)
    }

    pub fn check_top(&mut self, depth: usize) -> io::Result<()> {
        self.health.check()?;
        if depth.checked_add(1) != Some(self.count) {
            return self.health.finish(Err(invalid()));
        }
        self.read(depth).map(|_| ())
    }

    pub fn contains(&mut self, depth: usize, candidate: (u64, u64)) -> io::Result<bool> {
        self.check_top(depth)?;
        for index in 0..=depth {
            let frame = self.read(index)?;
            if (frame.device, frame.inode) == candidate {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::scan_sort::{NameSpool, SortBudget};

    fn fixture() -> (NameSpool, Stack, Frame) {
        let mut spool = NameSpool::new(SortBudget::default()).unwrap();
        let run = spool
            .sort([Ok("aa".into()), Ok("bb".into())], || false)
            .unwrap();
        let mut stack = Stack::new(spool.health()).unwrap();
        let frame = Frame {
            run,
            device: 1,
            inode: 2,
        };
        stack.write(0, frame).unwrap();
        stack.spill().unwrap();
        (spool, stack, frame)
    }

    fn assert_poisoned(spool: &mut NameSpool, stack: &mut Stack, frame: Frame) {
        assert!(stack.read(0).is_err());
        assert!(stack.write(0, frame).is_err());
        assert!(spool.open(frame.run).is_err());
        assert!(spool.sort([Ok("later".into())], || false).is_err());
    }

    #[test]
    fn damaged_or_misplaced_continuations_poison_the_scan_owner() {
        for damage in 0..5 {
            let (mut spool, mut stack, frame) = fixture();
            match damage {
                0 => stack.file().set_len(0).unwrap(),
                1 => stack.file().set_len(RECORD_BYTES as u64 - 1).unwrap(),
                2 => {
                    stack.file().seek(SeekFrom::End(0)).unwrap();
                    stack.file().write_all(&[0]).unwrap();
                }
                3 => {
                    stack.file().seek(SeekFrom::Start(9 * 8)).unwrap();
                    stack.file().write_all(&99_u64.to_le_bytes()).unwrap();
                }
                4 => {
                    stack.write(1, Frame { inode: 3, ..frame }).unwrap();
                    let mut bytes = [0; RECORD_BYTES];
                    let file = stack.file();
                    file.seek(SeekFrom::Start(offset(1).unwrap())).unwrap();
                    file.read_exact(&mut bytes).unwrap();
                    file.seek(SeekFrom::Start(0)).unwrap();
                    file.write_all(&bytes).unwrap();
                }
                _ => unreachable!(),
            }
            assert_poisoned(&mut spool, &mut stack, frame);
        }
    }

    #[test]
    fn cursor_updates_and_depth_reuse_resume_the_right_run() {
        let (spool, mut stack, frame) = fixture();
        let mut names = spool.open(frame.run).unwrap();
        assert_eq!(names.next().unwrap().unwrap(), "aa");
        let resumed = names.cursor();
        drop(names);
        stack
            .write(
                0,
                Frame {
                    run: resumed,
                    ..frame
                },
            )
            .unwrap();
        let mut names = spool.open(stack.read(0).unwrap().run).unwrap();
        assert_eq!(names.next().unwrap().unwrap(), "bb");
        assert!(names.next().unwrap().is_none());
        drop(names);

        stack.write(1, Frame { inode: 3, ..frame }).unwrap();
        stack.write(2, Frame { inode: 4, ..frame }).unwrap();
        assert!(stack.contains(2, (1, 2)).unwrap());
        assert!(stack.contains(2, (1, 3)).unwrap());
        assert!(!stack.contains(2, (1, 5)).unwrap());
        stack.truncate(1).unwrap();
        assert_eq!(stack.read(0).unwrap().run, resumed);
        stack.write(1, Frame { inode: 5, ..frame }).unwrap();
        assert!(stack.contains(1, (1, 5)).unwrap());
        assert!(!stack.contains(1, (1, 3)).unwrap());
    }

    #[test]
    fn automatic_spill_preserves_updated_and_truncated_continuations() {
        let (spool, _, frame) = fixture();
        let mut stack = Stack::new(spool.health()).unwrap();
        for depth in 0..RESIDENT_FRAMES {
            stack
                .write(
                    depth,
                    Frame {
                        inode: depth as u64,
                        ..frame
                    },
                )
                .unwrap();
        }
        assert!(matches!(stack.storage, Storage::Resident(_)));
        stack
            .write(
                RESIDENT_FRAMES - 1,
                Frame {
                    inode: 123,
                    ..frame
                },
            )
            .unwrap();
        stack
            .write(
                RESIDENT_FRAMES,
                Frame {
                    inode: 456,
                    ..frame
                },
            )
            .unwrap();
        assert!(matches!(stack.storage, Storage::Disk(_)));
        assert_eq!(stack.read(0).unwrap().run, frame.run);
        assert_eq!(stack.read(RESIDENT_FRAMES - 1).unwrap().inode, 123);
        let top = stack.read(RESIDENT_FRAMES).unwrap();
        assert_eq!(top.inode, 456);
        stack.truncate(1).unwrap();
        assert!(!stack.contains(0, (frame.device, 456)).unwrap());
        stack.write(1, top).unwrap();
        assert!(stack.contains(1, (frame.device, 456)).unwrap());
    }

    #[test]
    fn invalid_depths_and_discarded_slots_are_terminal() {
        for operation in 0..7 {
            let (mut spool, mut stack, frame) = fixture();
            stack.write(1, frame).unwrap();
            let rejected = match operation {
                0 => stack.write(3, frame).is_err(),
                1 => stack.write(0, frame).is_err(),
                2 => stack.truncate(0).is_err(),
                3 => stack.truncate(3).is_err(),
                4 => stack.check_top(0).is_err(),
                5 => stack.write(usize::MAX, frame).is_err(),
                6 => {
                    stack.truncate(1).unwrap();
                    stack.read(1).is_err()
                }
                _ => unreachable!(),
            };
            assert!(rejected);
            assert_poisoned(&mut spool, &mut stack, frame);
        }
        if let Ok(last) = usize::try_from(u64::MAX / RECORD_BYTES as u64) {
            assert!(offset(last).is_ok());
            if let Some(overflow) = last.checked_add(1) {
                assert!(offset(overflow).is_err());
            }
        }
    }

    #[test]
    fn top_update_cannot_repair_corrupt_or_unwritable_storage() {
        for corrupt in [true, false] {
            let (mut spool, mut stack, frame) = fixture();
            if corrupt {
                stack.file().seek(SeekFrom::Start(8)).unwrap();
                stack.file().write_all(&99_u64.to_le_bytes()).unwrap();
            } else {
                let replacement = tempfile::NamedTempFile::new().unwrap();
                stack.file().seek(SeekFrom::Start(0)).unwrap();
                std::io::copy(stack.file(), &mut replacement.as_file()).unwrap();
                stack.storage = Storage::Disk(File::open(replacement.path()).unwrap());
            }
            let error = stack.write(0, Frame { inode: 3, ..frame }).unwrap_err();
            if !corrupt {
                assert!(error.raw_os_error().is_some());
            }
            assert_poisoned(&mut spool, &mut stack, frame);
        }
    }
}
