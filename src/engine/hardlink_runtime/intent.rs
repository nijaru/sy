//! Discovery chooses topology/byte work, never metadata setter values.
use super::super::domain::{Entry, EntryIdentity, SyncOp};

pub(crate) struct GroupIntent {
    pub canonical_source: bool,
    coalesced_identity: Option<EntryIdentity>,
}
impl GroupIntent {
    pub(crate) fn new(first: &SyncOp) -> Self {
        Self {
            canonical_source: transfers_bytes(first),
            coalesced_identity: destination(first)
                .filter(|entry| entry.is_file())
                .and_then(|entry| entry.identity),
        }
    }
    pub(crate) fn include(&mut self, member: &SyncOp) {
        self.canonical_source |= transfers_bytes(member)
            || self.coalesced_identity.is_none()
            || destination(member).and_then(|entry| entry.identity) != self.coalesced_identity;
    }
}
pub(crate) fn destination(operation: &SyncOp) -> Option<&Entry> {
    match operation {
        SyncOp::Create { .. } | SyncOp::Skip { .. } => None,
        SyncOp::Update { destination, .. }
        | SyncOp::Replace { destination, .. }
        | SyncOp::Metadata { destination, .. }
        | SyncOp::Unchanged { destination, .. } => Some(destination),
    }
}
fn transfers_bytes(operation: &SyncOp) -> bool {
    matches!(
        operation,
        SyncOp::Create { .. } | SyncOp::Update { .. } | SyncOp::Replace { .. }
    )
}
