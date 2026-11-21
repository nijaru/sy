use super::scheduler::ResourceRequest;

/// Directory authority is captured at creation, not by a late path lookup.
#[derive(Debug)]
pub enum WorkResult {
    DirectoryPrepared(super::domain::EntryIdentity),
    Transfer(TransferSummary),
    Metadata,
}

/// Verified byte-transfer accounting returned by endpoint executors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferSummary {
    pub file_size: u64,
    pub digest: [u8; 32],
    pub literal_bytes: u64,
    pub reused_bytes: u64,
}

/// One concrete execution action paired with the scheduler resources it may
/// consume while running.
///
/// Semantic planning remains separate from admission control: the engine lowers
/// a `SyncOp` into an action with a bounded `ResourceRequest`, then admits it
/// through the shared scheduler before endpoint I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkItem<T> {
    action: T,
    resources: ResourceRequest,
}

impl<T> WorkItem<T> {
    pub const fn new(action: T, resources: ResourceRequest) -> Self {
        Self { action, resources }
    }

    pub const fn resources(&self) -> ResourceRequest {
        self.resources
    }

    pub const fn action(&self) -> &T {
        &self.action
    }

    pub fn into_action(self) -> T {
        self.action
    }

    pub fn into_parts(self) -> (T, ResourceRequest) {
        (self.action, self.resources)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_item_keeps_action_and_admission_request_together() {
        let resources = ResourceRequest {
            active_files: 1,
            buffered_bytes: 4 * 1024 * 1024,
            metadata_ops: 0,
            cpu_tasks: 1,
            network_writes: 1,
        };
        let item = WorkItem::new("file", resources);

        assert_eq!(item.action(), &"file");
        assert_eq!(item.resources(), resources);
        assert_eq!(item.into_parts(), ("file", resources));
    }
}
