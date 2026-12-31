//! Paged FIFO for deferred work and sorted listings. Small plans stay in RAM.
use super::{File, Path, Read, SyncError, Write};
use serde::{de::DeserializeOwned, Serialize};
use std::io::{self, Seek};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};

const PAGE: usize = 1024 * 1024;
const MAX_RECORD: usize = 64 * PAGE;

pub(super) struct Deferred<T> {
    data: Vec<u8>,
    scratch: Vec<u8>,
    file: Option<File>,
    pages: u64,
    count: u64,
    record: PhantomData<T>,
}

fn error(e: impl std::fmt::Display) -> SyncError {
    SyncError::at(Path::new(""), format!("deferred sync plan: {e}"))
}

fn checksum(index: u64, data: &[u8]) -> [u8; 32] {
    *blake3::Hasher::new()
        .update(&index.to_le_bytes())
        .update(data)
        .finalize()
        .as_bytes()
}

impl<T: Serialize + DeserializeOwned> Deferred<T> {
    pub(super) fn new() -> Self {
        Self {
            data: Vec::new(),
            scratch: Vec::new(),
            file: None,
            pages: 0,
            count: 0,
            record: PhantomData,
        }
    }

    pub(super) fn len(&self) -> u64 {
        self.count
    }

    pub(super) fn push(&mut self, item: T) -> Result<(), SyncError> {
        let mut bytes =
            postcard::to_extend(&item, std::mem::take(&mut self.scratch)).map_err(error)?;
        if bytes.len() > MAX_RECORD {
            return Err(error("record too large"));
        }
        if self.data.len() + bytes.len() > PAGE && !self.data.is_empty() {
            self.flush().map_err(error)?;
        }
        if bytes.len() > PAGE {
            self.data = bytes;
            self.flush().map_err(error)?;
            self.data = Vec::new();
        } else {
            if self.data.len() + bytes.len() > self.data.capacity()
                && self.data.capacity() > PAGE / 2
            {
                self.data.reserve_exact(PAGE - self.data.len());
            }
            self.data.extend_from_slice(&bytes);
            if bytes.capacity() <= 4096 {
                bytes.clear();
                self.scratch = bytes;
            }
        }
        self.count += 1;
        Ok(())
    }

    pub(super) fn spill(&mut self) -> Result<(), SyncError> {
        if !self.data.is_empty() {
            self.flush().map_err(error)?;
        }
        self.data = Vec::new();
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.file.is_none() {
            self.file = Some(tempfile::tempfile()?);
        }
        let file = self.file.as_mut().unwrap();
        file.write_all(&(self.data.len() as u32).to_le_bytes())?;
        file.write_all(&checksum(self.pages, &self.data))?;
        file.write_all(&self.data)?;
        self.pages += 1;
        self.data.clear();
        Ok(())
    }

    // Verify every spilled queue before admitting the first deletion. Replay
    // checks each page again before decoding any paths from it.
    pub(super) fn prepare(&mut self, cancelled: &AtomicBool) -> Result<(), SyncError> {
        if self.file.is_none() {
            return Ok(());
        }
        if !self.data.is_empty() {
            self.flush().map_err(error)?;
        }
        let file = self.file.as_mut().unwrap();
        file.rewind().map_err(error)?;
        for index in 0..self.pages {
            if cancelled.load(Ordering::Acquire) {
                return Err(error("cancelled"));
            }
            read_page(file, index, &mut self.data)?;
        }
        if file.read(&mut [0]).map_err(error)? != 0 {
            return Err(error("trailing bytes"));
        }
        self.data = Vec::new();
        file.rewind().map_err(error)
    }

    pub(super) fn drain(&mut self) -> Reader<T> {
        Reader {
            remaining: self.count,
            plan: std::mem::replace(self, Self::new()),
            page: 0,
            offset: 0,
        }
    }
}

pub(super) struct Reader<T> {
    plan: Deferred<T>,
    remaining: u64,
    page: u64,
    offset: usize,
}

impl<T> Reader<T> {
    pub(super) fn rewind(&mut self) -> Result<(), SyncError> {
        if let Some(file) = self.plan.file.as_mut() {
            file.rewind().map_err(error)?;
            self.plan.data = Vec::new();
        }
        self.remaining = self.plan.count;
        self.page = 0;
        self.offset = 0;
        Ok(())
    }
}

impl<T: DeserializeOwned> Reader<T> {
    fn read_item(&mut self) -> Result<T, SyncError> {
        let plan = &mut self.plan;
        if self.offset == plan.data.len() {
            let file = plan.file.as_mut().ok_or_else(|| error("missing page"))?;
            read_page(file, self.page, &mut plan.data)?;
            self.page += 1;
            self.offset = 0;
        }
        let (item, rest) = postcard::take_from_bytes(&plan.data[self.offset..]).map_err(error)?;
        self.offset = plan.data.len() - rest.len();
        Ok(item)
    }
}

impl<T: DeserializeOwned> Iterator for Reader<T> {
    type Item = Result<T, SyncError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.remaining = self.remaining.checked_sub(1)?;
        Some(self.read_item())
    }
}

fn read_page(file: &mut File, index: u64, data: &mut Vec<u8>) -> Result<(), SyncError> {
    let mut len = [0; 4];
    let mut expected = [0; 32];
    file.read_exact(&mut len).map_err(error)?;
    file.read_exact(&mut expected).map_err(error)?;
    let len = u32::from_le_bytes(len) as usize;
    if !(1..=MAX_RECORD).contains(&len) {
        return Err(error("invalid page size"));
    }
    data.resize(len, 0);
    file.read_exact(data).map_err(error)?;
    if checksum(index, data) != expected {
        return Err(error("corrupt page"));
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    fn spilled() -> Deferred<OsString> {
        let mut queue = Deferred::new();
        for i in 0..5 {
            queue
                .push(OsString::from_vec(vec![255 - i; PAGE / 3]))
                .unwrap();
        }
        assert!(queue.file.is_some());
        queue
    }

    #[test]
    fn replay_preserves_order_and_raw_names() {
        let mut queue = spilled();
        queue.prepare(&AtomicBool::new(false)).unwrap();
        for (index, item) in queue.drain().enumerate() {
            assert!(item.unwrap() == OsString::from_vec(vec![255 - index as u8; PAGE / 3]));
        }
    }

    #[test]
    fn rewind_discards_buffered_bytes_and_checks_the_page_again() {
        let mut queue = spilled();
        queue.prepare(&AtomicBool::new(false)).unwrap();
        let mut reader = queue.drain();
        let first = reader.next().unwrap().unwrap();
        reader.rewind().unwrap();
        assert!(reader.next().unwrap().unwrap() == first);
        reader.plan.file.as_ref().unwrap().set_len(0).unwrap();
        reader.rewind().unwrap();
        assert!(reader.next().unwrap().is_err());
    }

    #[test]
    fn reject_truncation_before_work_and_corruption_during_replay() {
        let mut queue = spilled();
        queue.file.as_ref().unwrap().set_len(100).unwrap();
        assert!(queue.prepare(&AtomicBool::new(false)).is_err());

        let mut queue = spilled();
        queue.prepare(&AtomicBool::new(false)).unwrap();
        let file = queue.file.as_mut().unwrap();
        file.seek(io::SeekFrom::Start(50)).unwrap();
        file.write_all(&[0]).unwrap();
        file.rewind().unwrap();
        assert!(queue.drain().next().unwrap().is_err());
    }
}
