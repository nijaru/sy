//! Planned BACKUP outputs reserve their names and containing directories from
//! mirror deletion. This is a private path-membership index, not publication
//! evidence or SOURCE-removal authority.
use super::{DeleteAction, EntryKind, RelativePath};
use crate::engine::disk_radix::DiskRadix;
use std::io;
use std::path::Path;

pub(crate) struct BackupRetention {
    // Taking the owner leaves a terminal state until its blocking worker joins.
    index: Result<Option<DiskRadix>, ()>,
}

impl Default for BackupRetention {
    fn default() -> Self {
        Self { index: Ok(None) }
    }
}

fn key(path: &Path, directory: bool) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(b"sy planned backup retention path v1");
    hash.update(&[u8::from(directory)]);
    // Path equality ignores redundant separators and internal `.` components.
    // Length-delimited native components preserve that equality without merging
    // distinct basenames or depending on a display/Unicode normalization.
    for component in path.components() {
        let bytes = component.as_os_str().as_encoded_bytes();
        hash.update(&bytes.len().to_le_bytes());
        hash.update(bytes);
    }
    *hash.finalize().as_bytes()
}

fn incomplete() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "incomplete backup retention index",
    )
}

fn join_error(error: tokio::task::JoinError) -> io::Error {
    io::Error::other(error.to_string())
}

impl BackupRetention {
    pub(super) fn is_empty(&self) -> bool {
        matches!(self.index, Ok(None))
    }

    pub(crate) async fn record(&mut self, output: RelativePath) -> io::Result<()> {
        let index = std::mem::replace(&mut self.index, Err(())).map_err(|()| incomplete())?;
        let index = tokio::task::spawn_blocking(move || {
            let mut index = match index {
                Some(index) => index,
                None => DiskRadix::new()?,
            };
            let output_key = key(output.as_path(), false);
            if index.get(output_key)?.is_none() {
                index.insert(output_key, 0)?;
            }
            for parent in output.as_path().ancestors().skip(1) {
                if parent.as_os_str().is_empty() {
                    break;
                }
                let parent_key = key(parent, true);
                if index.get(parent_key)?.is_none() {
                    index.insert(parent_key, 0)?;
                }
            }
            Ok::<_, io::Error>(index)
        })
        .await
        .map_err(join_error)??;
        self.index = Ok(Some(index));
        Ok(())
    }

    pub(super) async fn retains(&mut self, action: &DeleteAction) -> io::Result<bool> {
        if matches!(self.index, Ok(None)) {
            return Ok(false);
        }
        let index = std::mem::replace(&mut self.index, Err(()))
            .map_err(|()| incomplete())?
            .ok_or_else(incomplete)?;
        let output_key = key(action.path.as_path(), false);
        let parent_key =
            (action.kind == EntryKind::Directory).then(|| key(action.path.as_path(), true));
        let (index, retained) = tokio::task::spawn_blocking(move || {
            let mut index = index;
            let retained = index.get(output_key)?.is_some()
                || match parent_key {
                    Some(key) => index.get(key)?.is_some(),
                    None => false,
                };
            Ok::<_, io::Error>((index, retained))
        })
        .await
        .map_err(join_error)??;
        self.index = Ok(Some(index));
        Ok(retained)
    }
}
