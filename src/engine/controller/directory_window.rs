//! Keep independent directory branches moving without changing the order in
//! which receipts are written back to the journal.
use super::{
    checked_add, combine_owned_result, ControllerError, FinalizeMetadata, RelativePath, Result,
};
use crate::engine::directory::DirectoryPhase;
use futures::future::BoxFuture;
use std::collections::VecDeque;
use tokio::task::{JoinError, JoinSet};

// One journal record may cross this soft limit; its size is independently
// bounded by the journal. Reserve for both the work and its receipt paths.
const LOOKAHEAD_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy)]
pub(super) enum DirectoryGrouping {
    Scalar,
    Chain,
    Siblings(usize),
    NestedSiblings(usize),
}

impl DirectoryGrouping {
    pub(super) fn new(chains: bool, pages: Option<std::num::NonZeroUsize>) -> Self {
        match pages {
            Some(size) => Self::Siblings(size.get()),
            None if chains => Self::Chain,
            None => Self::Scalar,
        }
    }

    pub(super) fn limit(self) -> usize {
        match self {
            Self::Scalar => 1,
            Self::Chain => crate::protocol::directory_chain::MAX_DIRECTORY_CHAIN,
            Self::Siblings(size) | Self::NestedSiblings(size) => size,
        }
    }

    pub(super) fn accepts(self, path: &RelativePath) -> bool {
        match self {
            Self::Scalar => false,
            Self::Chain => {
                super::chain_path_fits(path, crate::protocol::directory_chain::MAX_CHAIN_PATH_BYTES)
            }
            Self::Siblings(_) => path.parent().is_none(),
            Self::NestedSiblings(_) => true,
        }
    }

    pub(super) fn can_finalize(self, item: &FinalizeMetadata) -> bool {
        self.accepts(&item.path)
            && matches!(item.target, super::DirectoryTarget::Observed(_))
            && match self {
                Self::Siblings(_) | Self::NestedSiblings(_) => item.preserve_source,
                Self::Chain => item.unix_mode.is_none() && item.modified.is_some(),
                Self::Scalar => false,
            }
    }

    pub(super) fn is_page(self) -> bool {
        matches!(self, Self::Siblings(_) | Self::NestedSiblings(_))
    }

    pub(super) fn related(self, parent: &RelativePath, child: &RelativePath) -> bool {
        if self.is_page() {
            parent.as_path().parent() == child.as_path().parent()
        } else {
            child.as_path().parent() == Some(parent.as_path())
        }
    }
}

pub(super) enum DirectoryJob<T> {
    Waiting(BoxFuture<'static, Result<T>>),
    Running,
    Done(T),
}

pub(super) struct DirectorySlotKey {
    pub(super) path: RelativePath,
    siblings: Vec<RelativePath>,
    bytes: usize,
    entries: usize,
}

impl DirectorySlotKey {
    pub(super) fn new(metadata: &FinalizeMetadata) -> Self {
        Self {
            path: metadata.path.clone(),
            siblings: Vec::new(),
            bytes: 3 * (path_bytes(&metadata.path) + path_bytes(&metadata.source_path)),
            entries: 1,
        }
    }

    pub(super) fn extend_finalize(&mut self, group: DirectoryGrouping, path: &RelativePath) {
        match group {
            // The shallowest chain member covers all earlier descendants.
            DirectoryGrouping::Chain => self.path = path.clone(),
            DirectoryGrouping::NestedSiblings(_) => self.siblings.push(path.clone()),
            DirectoryGrouping::Siblings(_) => {}
            DirectoryGrouping::Scalar => unreachable!(),
        }
    }

    fn conflicts(&self, earlier: &Self) -> bool {
        let path = self.path.as_path();
        let previous = earlier.path.as_path();
        // In reverse preorder only the later page can contain an ancestor.
        // All earlier siblings share a parent, so one represents their ancestry.
        path.starts_with(previous)
            || previous.starts_with(path)
            || (!self.siblings.is_empty()
                && previous.parent() != path.parent()
                && self
                    .siblings
                    .iter()
                    .any(|p| previous.starts_with(p.as_path())))
    }
}

struct Slot<T> {
    key: DirectorySlotKey,
    job: DirectoryJob<T>,
}

pub(super) struct DirectoryWindow<T> {
    slots: VecDeque<Slot<T>>,
    tasks: JoinSet<(usize, Result<T>)>,
    head: usize,
    next_candidate: usize,
    completed: u64,
    bytes: usize,
    entries: usize,
    width: usize,
    lookahead: usize,
}

impl<T: Send + 'static> DirectoryWindow<T> {
    pub(super) fn new(width: usize) -> Self {
        Self {
            slots: VecDeque::new(),
            tasks: JoinSet::new(),
            head: 0,
            next_candidate: 0,
            completed: 0,
            bytes: 0,
            entries: 0,
            width,
            // Depth-first journals often put a chain of dependencies ahead
            // of an independent branch. Look further without admitting more
            // operations or raising the path byte budget.
            lookahead: width.saturating_mul(8).min(1024),
        }
    }

    pub(super) fn for_execution(width: usize, group: DirectoryGrouping) -> Self {
        let mut window = Self::new(width);
        if group.is_page() {
            let records = group.limit();
            // A slot owns a page of independent siblings, not one chain.
            // Keep the path byte ceiling, but allow one full flight of records.
            window.lookahead = width.saturating_mul(records).min(2048);
        }
        window
    }

    pub(super) fn has_room(&self) -> bool {
        self.entries < self.lookahead && self.bytes < LOOKAHEAD_BYTES
    }

    pub(super) fn extend_key(
        &self,
        key: &mut DirectorySlotKey,
        metadata: &FinalizeMetadata,
    ) -> bool {
        let extra = 3 * (path_bytes(&metadata.path) + path_bytes(&metadata.source_path));
        if self.entries + key.entries >= self.lookahead
            || self.bytes + key.bytes + extra > LOOKAHEAD_BYTES
        {
            return false;
        }
        key.entries += 1;
        key.bytes += extra;
        true
    }

    pub(super) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub(super) fn completed(&self) -> u64 {
        self.completed
    }

    pub(super) fn push(&mut self, key: DirectorySlotKey, job: DirectoryJob<T>) {
        debug_assert!(self.has_room());
        self.bytes += key.bytes;
        self.entries += key.entries;
        self.slots.push_back(Slot { key, job });
    }

    pub(super) fn pop_done(&mut self) -> Option<T> {
        if !matches!(self.slots.front()?.job, DirectoryJob::Done(_)) {
            return None;
        }
        let slot = self.slots.pop_front().expect("checked the first slot");
        let DirectoryJob::Done(done) = slot.job else {
            unreachable!("checked that the first slot completed");
        };
        self.head += 1;
        self.next_candidate = self.next_candidate.saturating_sub(1);
        self.bytes -= slot.key.bytes;
        self.entries -= slot.key.entries;
        Some(done)
    }

    pub(super) async fn pump(
        &mut self,
        phase: &DirectoryPhase,
        check_active: impl Fn() -> Result<()>,
        wait_for_head: bool,
    ) -> Result<()> {
        loop {
            while let Some(joined) = self.tasks.try_join_next() {
                self.complete(joined)?;
            }
            self.start_ready(phase, &check_active)?;
            if !wait_for_head
                || matches!(
                    self.slots.front().map(|slot| &slot.job),
                    Some(DirectoryJob::Done(_))
                )
            {
                return Ok(());
            }
            let joined = self.tasks.join_next().await.ok_or_else(|| {
                ControllerError::Worker("directory window stopped with unfinished entries".into())
            })?;
            self.complete(joined)?;
        }
    }

    fn start_ready(
        &mut self,
        phase: &DirectoryPhase,
        check_active: impl Fn() -> Result<()>,
    ) -> Result<()> {
        while self.next_candidate < self.slots.len() && self.tasks.len() < self.width {
            let i = self.next_candidate;
            self.next_candidate += 1;
            if !matches!(self.slots[i].job, DirectoryJob::Waiting(_)) {
                continue;
            }
            let key = &self.slots[i].key;
            // The source journal is preorder for preparation, reverse preorder
            // for finalization. A related earlier operation must finish first;
            // no unread operation can be a predecessor in either direction.
            if self.slots.iter().take(i).any(|earlier| {
                !matches!(earlier.job, DirectoryJob::Done(_)) && key.conflicts(&earlier.key)
            }) {
                continue;
            }
            check_active()?;
            let DirectoryJob::Waiting(work) =
                std::mem::replace(&mut self.slots[i].job, DirectoryJob::Running)
            else {
                unreachable!("checked that the slot is waiting");
            };
            let index = self.head + i;
            self.tasks
                .spawn(phase.scope(async move { (index, work.await) }));
        }
        Ok(())
    }

    fn complete(
        &mut self,
        joined: std::result::Result<(usize, Result<T>), JoinError>,
    ) -> Result<()> {
        let (index, result) = joined.map_err(|error| ControllerError::Worker(error.to_string()))?;
        let slot = &mut self.slots[index - self.head];
        debug_assert!(matches!(slot.job, DirectoryJob::Running));
        slot.job = DirectoryJob::Done(result?);
        // Appending jobs cannot unblock earlier entries. Only a completion
        // can change their readiness, so avoid rescanning on each append.
        self.next_candidate = 0;
        self.completed = checked_add(
            self.completed,
            slot.key.entries as u64,
            "directory completion",
        )?;
        Ok(())
    }

    pub(super) async fn drain(&mut self, mut result: Result<()>) -> Result<()> {
        // Do not poll queued work on failure or abort admitted native work.
        while let Some(joined) = self.tasks.join_next().await {
            result = combine_owned_result(result, self.complete(joined));
        }
        result
    }
}

fn path_bytes(path: &RelativePath) -> usize {
    path.as_path().as_os_str().as_encoded_bytes().len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    fn key(path: &str) -> DirectorySlotKey {
        DirectorySlotKey {
            path: RelativePath::new(path).unwrap(),
            siblings: Vec::new(),
            bytes: path.len(),
            entries: 1,
        }
    }

    #[test]
    fn nested_pages_charge_every_member_and_wait_for_any_members_descendants() {
        let group = DirectoryGrouping::NestedSiblings(2);
        let mut window = DirectoryWindow::for_execution(1, group);
        let mut page = key("a/z");
        let path = RelativePath::new("a/y").unwrap();
        let id = crate::engine::domain::EntryIdentity::from_bytes([1; 32]);
        let next = FinalizeMetadata {
            path: path.clone(),
            source_path: path.clone(),
            source_identity: id,
            target: super::super::DirectoryTarget::Observed(id),
            preserve_source: true,
            unix_mode: None,
            modified: None,
        };
        assert!(group.related(&page.path, &path));
        assert!(!group.related(&page.path, &key("b/y").path));
        assert!(!group.related(&page.path, &key("a").path));
        window.bytes = LOOKAHEAD_BYTES - page.bytes - 1;
        assert!(!window.extend_key(&mut page, &next));
        window.bytes = 0;
        assert!(window.extend_key(&mut page, &next));
        page.extend_finalize(group, &path);
        assert!(!window.extend_key(&mut page, &next));
        assert!(page.conflicts(&key("a/y/child")));
        assert!(page.conflicts(&key("a/z/child")));
        assert!(!page.conflicts(&key("a/x/child")));
        assert!(!page.conflicts(&key("a/x")));
        assert!(key("a").conflicts(&page));
        window.push(page, DirectoryJob::Done(()));
        assert!(!window.has_room());
        window.pop_done().unwrap();
        assert!(window.has_room());
        assert_eq!(window.bytes, 0);
    }

    #[tokio::test]
    async fn cancelled_window_drains_an_admitted_page_without_starting_its_parent() {
        let group = DirectoryGrouping::NestedSiblings(2);
        let mut window = DirectoryWindow::for_execution(2, group);
        let phase = DirectoryPhase::new(2);
        let mut page = key("a/y");
        page.extend_finalize(group, &key("a/x").path);
        page.entries = 2;
        let (release, wait) = oneshot::channel();
        window.push(
            page,
            DirectoryJob::Waiting(Box::pin(async {
                wait.await.unwrap();
                Ok(())
            })),
        );
        window.push(
            key("a"),
            DirectoryJob::Waiting(Box::pin(async {
                panic!("parent finalized after cancellation")
            })),
        );
        window.pump(&phase, || Ok(()), false).await.unwrap();
        release.send(()).unwrap();
        let cancelled = Err(ControllerError::Cancelled { removed_sources: 0 });
        assert!(matches!(
            window.drain(cancelled).await,
            Err(ControllerError::Cancelled { .. })
        ));
        assert_eq!(window.completed(), 2);
        phase.finish().await.unwrap();
    }

    #[test]
    fn removing_one_receipt_does_not_always_free_path_budget() {
        let mut window = DirectoryWindow::new(2);
        window.push(key("a"), DirectoryJob::Done(()));
        let mut big = key("b");
        big.bytes = LOOKAHEAD_BYTES;
        window.push(big, DirectoryJob::Done(()));
        assert!(!window.has_room());
        assert!(window.pop_done().is_some());
        assert!(!window.has_room());
        assert!(window.pop_done().is_some());
        assert!(window.has_room());
    }

    #[tokio::test]
    async fn independent_branch_bypasses_dependency_but_receipts_stay_ordered() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for (first, second) in [("a", "a/child"), ("a/child", "a")] {
                let mut window = DirectoryWindow::new(2);
                let phase = DirectoryPhase::new(2);
                let (release, wait) = oneshot::channel();
                let (dependent_started, mut dependent) = oneshot::channel();
                let (independent_started, independent) = oneshot::channel();
                window.push(
                    key(first),
                    DirectoryJob::Waiting(Box::pin(async {
                        wait.await.unwrap();
                        Ok(0)
                    })),
                );
                window.pump(&phase, || Ok(()), false).await.unwrap();
                window.push(
                    key(second),
                    DirectoryJob::Waiting(Box::pin(async {
                        dependent_started.send(()).unwrap();
                        Ok(1)
                    })),
                );
                window.pump(&phase, || Ok(()), false).await.unwrap();
                window.push(
                    key("b"),
                    DirectoryJob::Waiting(Box::pin(async {
                        independent_started.send(()).unwrap();
                        Ok(2)
                    })),
                );
                window.pump(&phase, || Ok(()), false).await.unwrap();
                independent.await.unwrap();
                assert_eq!(
                    dependent.try_recv().unwrap_err(),
                    oneshot::error::TryRecvError::Empty
                );
                assert!(window.pop_done().is_none());
                release.send(()).unwrap();
                let mut receipts = Vec::new();
                while !window.is_empty() {
                    window.pump(&phase, || Ok(()), true).await.unwrap();
                    receipts.extend(std::iter::from_fn(|| window.pop_done()));
                }
                dependent.await.unwrap();
                assert_eq!(receipts, [0, 1, 2]);
                phase.finish().await.unwrap();
            }
        })
        .await
        .unwrap();
    }
}
