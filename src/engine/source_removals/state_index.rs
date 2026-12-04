//! SOURCE-unlink continuation payload in the private checked scratch map.
use crate::engine::domain::EntryIdentity;
use crate::rooted_fs::HardlinkSourceState;
use crate::scratch_index::ScratchIndex;
use std::io;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Continuation {
    // The immutable actual-input baseline. Only confirmed SOURCE unlinks
    // advance current; neither fresh stats nor DEST retirement replace original.
    pub original: EntryIdentity,
    // None is a confirmed terminal unlink, not an inode version to adopt.
    pub current: Option<HardlinkSourceState>,
    pub pending: u64,
}

const PAYLOAD_BYTES: usize = 41 + HardlinkSourceState::ENCODED_BYTES;
pub(super) type StateIndex = ScratchIndex<PAYLOAD_BYTES>;

impl StateIndex {
    pub(super) fn get(&mut self, key: [u8; 32]) -> io::Result<Option<Continuation>> {
        self.get_bytes(key)?
            .map(|bytes| {
                let mut identity = [0; 32];
                identity.copy_from_slice(&bytes[..32]);
                let pending = u64::from_le_bytes(bytes[32..40].try_into().expect("fixed payload"));
                let current = match bytes[40] {
                    0 if pending == 0 && bytes[41..].iter().all(|&byte| byte == 0) => None,
                    1 if pending != 0 => Some(HardlinkSourceState::decode(&bytes[41..])?),
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid SOURCE continuation tag",
                        ))
                    }
                };
                Ok(Continuation {
                    original: EntryIdentity::from_bytes(identity),
                    current,
                    pending,
                })
            })
            .transpose()
    }

    pub(super) fn set(&mut self, key: [u8; 32], state: Continuation) -> io::Result<()> {
        let mut bytes = [0; PAYLOAD_BYTES];
        bytes[..32].copy_from_slice(state.original.as_bytes());
        if state.current.is_some() != (state.pending != 0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "SOURCE continuation count mismatch",
            ));
        }
        bytes[32..40].copy_from_slice(&state.pending.to_le_bytes());
        if let Some(current) = state.current {
            bytes[40] = 1;
            bytes[41..].copy_from_slice(&current.encode());
        }
        self.set_bytes(key, bytes)
    }
}
