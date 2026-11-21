//! Fixed observations for actual running SOURCE I/O and native FD exclusion.
//! Accepted object versions belong to the authenticated SOURCE catalogue, not
//! this active-worker registry. No native effect may rebase a running reader.
use super::*;
use std::collections::HashMap;
use std::sync::{Condvar, Mutex, Weak};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Inode {
    device: u64,
    inode: u64,
}

#[derive(Default)]
pub(super) struct Activity {
    objects: Mutex<HashMap<Inode, Weak<Object>>>,
    pub(super) captures: Arc<tokio::sync::RwLock<()>>,
}

#[derive(Default)]
struct Object {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    readers: HashMap<u64, Option<libc::stat>>,
    next_reader: u64,
    writer: bool,
}

fn poisoned() -> RootedFsError {
    RootedFsError::SourceActivityTerminal
}

impl Activity {
    #[allow(clippy::unnecessary_cast)] // Native libc widths differ.
    fn object(&self, file: &File) -> Result<Arc<Object>> {
        let stat = stat_fd(file.as_raw_fd())?;
        let key = Inode {
            device: stat.st_dev as u64,
            inode: stat.st_ino as u64,
        };
        let mut objects = self.objects.lock().map_err(|_| poisoned())?;
        objects.retain(|_, object| object.strong_count() != 0);
        if let Some(object) = objects.get(&key).and_then(Weak::upgrade) {
            return Ok(object);
        }
        let object = Arc::new(Object::default());
        objects.insert(key, Arc::downgrade(&object));
        Ok(object)
    }

    // Registration and the baseline stat share the native writer's lock. The
    // actual reader also pins this exact file, including after cancellation.
    pub(super) fn read(&self, file: &File) -> Result<ReadLease> {
        let object = self.object(file)?;
        let mut state = object.state.lock().map_err(|_| poisoned())?;
        while state.writer {
            state = object.changed.wait(state).map_err(|_| poisoned())?;
        }
        let id = state.next_reader;
        state.next_reader = id.checked_add(1).ok_or_else(poisoned)?;
        state.readers.insert(id, Some(stat_fd(file.as_raw_fd())?));
        drop(state);
        Ok(ReadLease { object, id })
    }

    /// Called only inside executing synchronous native work, never before its
    /// dispatch. Writers wait for other native effects, not for SOURCE readers:
    /// streaming readers may need future blocking chunks or staging writes.
    pub(super) fn write(&self, file: Arc<File>) -> Result<WriteLease> {
        let object = self.object(&file)?;
        let mut state = object.state.lock().map_err(|_| poisoned())?;
        while state.writer {
            state = object.changed.wait(state).map_err(|_| poisoned())?;
        }
        state.writer = true;
        drop(state);
        Ok(WriteLease { object, file })
    }
}

// These are observations, not creator/retirement permission. Native confinement,
// original bindings, exact effect deltas and cancellation still own admission.
pub(super) struct ReadLease {
    object: Arc<Object>,
    id: u64,
}

impl ReadLease {
    pub(super) fn verify(&self, file: &File) -> Result<bool> {
        let mut state = self.object.state.lock().map_err(|_| poisoned())?;
        while state.writer {
            state = self.object.changed.wait(state).map_err(|_| poisoned())?;
        }
        let observation = state.readers.get_mut(&self.id).ok_or_else(poisoned)?;
        let actual = stat_fd(file.as_raw_fd())?;
        if observation
            .as_ref()
            .is_some_and(|before| staging::same_observation(before, &actual))
        {
            return Ok(true);
        }
        // Failure is sticky even if a later foreign edit restores metadata.
        *observation = None;
        Ok(false)
    }
}

pub(super) struct WriteLease {
    object: Arc<Object>,
    // Pinning the actual FD prevents inode-number reuse within this activity.
    file: Arc<File>,
}

impl Drop for ReadLease {
    fn drop(&mut self) {
        if let Ok(mut state) = self.object.state.lock() {
            state.readers.remove(&self.id);
        }
    }
}

impl Drop for WriteLease {
    fn drop(&mut self) {
        if let Ok(mut state) = self.object.state.lock() {
            let actual = stat_fd(self.file.as_raw_fd()).ok();
            for observation in state.readers.values_mut() {
                let matches = observation
                    .as_ref()
                    .zip(actual.as_ref())
                    .is_some_and(|(expected, actual)| staging::same_observation(expected, actual));
                if !matches {
                    // Unrecorded changes and failed native observations do not
                    // become successful reads through cleanup or cancellation.
                    *observation = None;
                }
            }
            state.writer = false;
        }
        self.object.changed.notify_all();
    }
}

#[cfg(test)]
mod tests;
