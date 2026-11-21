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
    pub current: HardlinkSourceState,
}

const PAYLOAD_BYTES: usize = 32 + HardlinkSourceState::ENCODED_BYTES;
pub(super) type StateIndex = ScratchIndex<PAYLOAD_BYTES>;

impl StateIndex {
    pub(super) fn get(&mut self, key: [u8; 32]) -> io::Result<Option<Continuation>> {
        self.get_bytes(key)?
            .map(|bytes| {
                let mut identity = [0; 32];
                identity.copy_from_slice(&bytes[..32]);
                Ok(Continuation {
                    original: EntryIdentity::from_bytes(identity),
                    current: HardlinkSourceState::decode(&bytes[32..])?,
                })
            })
            .transpose()
    }

    pub(super) fn set(&mut self, key: [u8; 32], state: Continuation) -> io::Result<()> {
        let mut bytes = [0; PAYLOAD_BYTES];
        bytes[..32].copy_from_slice(state.original.as_bytes());
        bytes[32..].copy_from_slice(&state.current.encode());
        self.set_bytes(key, bytes)
    }
}
