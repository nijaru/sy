use super::delete_journal::{DeleteJournal, DeleteJournalReader, DeleteKind};
use super::domain::{Entry, EntryIdentity, EntryKind, InvalidRelativePath, RelativePath};
use std::io;

mod backup_retention;
pub(crate) use backup_retention::BackupRetention;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteLimit {
    Unlimited,
    Percentage(u8),
    Count(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeletePolicy {
    pub limit: DeleteLimit,
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteAction {
    pub path: RelativePath,
    pub kind: EntryKind,
    pub identity: Option<EntryIdentity>,
}

#[derive(Debug, thiserror::Error)]
pub enum DeletePlanError {
    #[error(transparent)]
    Journal(#[from] io::Error),

    #[error(transparent)]
    InvalidPath(#[from] InvalidRelativePath),

    #[error(
        "deletion threshold exceeded: {delete_candidates} of {eligible_destination_entries} eligible destination entries exceeds {threshold}%"
    )]
    ThresholdExceeded {
        eligible_destination_entries: u64,
        delete_candidates: u64,
        threshold: u8,
    },

    #[error("deletion count limit exceeded: {delete_candidates} candidates exceeds limit {limit}")]
    CountExceeded { delete_candidates: u64, limit: u64 },

    #[error("delete preflight {0} counter overflow")]
    CounterOverflow(&'static str),

    #[error("delete preflight {0} counter underflow")]
    CounterUnderflow(&'static str),
}

pub type Result<T> = std::result::Result<T, DeletePlanError>;

pub fn enforce_delete_policy(
    policy: DeletePolicy,
    eligible_destination_entries: u64,
    delete_candidates: u64,
) -> Result<()> {
    if policy.force && policy.limit != DeleteLimit::Count(0) {
        return Ok(());
    }

    match policy.limit {
        DeleteLimit::Unlimited => Ok(()),
        DeleteLimit::Percentage(threshold) => {
            if eligible_destination_entries != 0
                && u128::from(delete_candidates) * 100
                    > u128::from(eligible_destination_entries) * u128::from(threshold)
            {
                Err(DeletePlanError::ThresholdExceeded {
                    eligible_destination_entries,
                    delete_candidates,
                    threshold,
                })
            } else {
                Ok(())
            }
        }
        DeleteLimit::Count(limit) => {
            if delete_candidates > limit {
                Err(DeletePlanError::CountExceeded {
                    delete_candidates,
                    limit,
                })
            } else {
                Ok(())
            }
        }
    }
}

#[derive(Debug)]
struct CandidateDirectory {
    path: RelativePath,
    protected: bool,
}

/// Exact, bounded-memory delete preflight state for one ordered merge.
///
/// The caller decides whether each destination entry is in deletion scope. An
/// out-of-scope directory implicitly protects its entire destination subtree,
/// matching filtered-directory semantics without requiring a source HashSet.
/// Candidate records are written directly to disk; memory grows only with the
/// current directory nesting depth.
pub struct DeleteTracker {
    policy: DeletePolicy,
    journal: DeleteJournal,
    eligible_destination_entries: u64,
    delete_candidates: u64,
    excluded_subtree: Option<RelativePath>,
    candidate_directories: Vec<CandidateDirectory>,
}

impl DeleteTracker {
    pub async fn new(policy: DeletePolicy) -> Result<Self> {
        Ok(Self {
            policy,
            journal: DeleteJournal::new().await?,
            eligible_destination_entries: 0,
            delete_candidates: 0,
            excluded_subtree: None,
            candidate_directories: Vec::new(),
        })
    }

    /// A source-backed descendant makes any still-open destination-only parent
    /// non-deletable even when the source-side directory entry itself was
    /// filtered before reconciliation.
    pub async fn observe_source_only(&mut self, source: &Entry) -> Result<()> {
        self.close_candidate_directories(&source.path);
        self.protect_candidate_directories().await
    }

    pub async fn observe_matched(&mut self, destination: &Entry, in_scope: bool) -> Result<()> {
        self.close_candidate_directories(&destination.path);
        if self.destination_is_eligible(destination, in_scope) {
            self.eligible_destination_entries =
                checked_add(self.eligible_destination_entries, 1, "eligible destination")?;
        }
        self.protect_candidate_directories().await
    }

    pub async fn observe_destination_only(
        &mut self,
        destination: &Entry,
        in_scope: bool,
    ) -> Result<bool> {
        self.close_candidate_directories(&destination.path);
        if self.destination_is_eligible(destination, in_scope) {
            self.eligible_destination_entries =
                checked_add(self.eligible_destination_entries, 1, "eligible destination")?;
            self.delete_candidates = checked_add(self.delete_candidates, 1, "delete candidate")?;
            self.append_candidate(destination).await?;
            Ok(true)
        } else {
            self.protect_candidate_directories().await?;
            Ok(false)
        }
    }

    /// Record a destination descendant discarded because its parent directory
    /// is being transactionally replaced by another entry kind.
    ///
    /// The descendant is counted in `eligible_destination_entries` and
    /// `delete_candidates` so delete threshold and limit policies are strictly
    /// enforced before any mutation, but it is NOT appended to the deletion
    /// journal because cleanup is owned by the transition transaction.
    pub async fn observe_replaced_directory_descendant(
        &mut self,
        destination: &Entry,
    ) -> Result<()> {
        self.close_candidate_directories(&destination.path);
        self.eligible_destination_entries =
            checked_add(self.eligible_destination_entries, 1, "eligible destination")?;
        self.delete_candidates = checked_add(self.delete_candidates, 1, "delete candidate")?;
        Ok(())
    }

    pub async fn finish(self) -> Result<DeletePlan> {
        let plan = self.finish_for_preflight().await?;
        plan.enforce_policy()?;
        Ok(plan)
    }

    pub(crate) async fn finish_for_preflight(self) -> Result<DeletePlan> {
        Ok(DeletePlan {
            policy: self.policy,
            eligible_destination_entries: self.eligible_destination_entries,
            delete_candidates: self.delete_candidates,
            replay: DeleteReplay {
                journal: self.journal.seal().await?,
                protected_directories: Vec::new(),
                backups: BackupRetention::default(),
            },
        })
    }

    fn close_candidate_directories(&mut self, current: &RelativePath) {
        while self
            .candidate_directories
            .last()
            .is_some_and(|candidate| !current.as_path().starts_with(candidate.path.as_path()))
        {
            self.candidate_directories.pop();
        }
    }

    fn destination_is_eligible(&mut self, entry: &Entry, in_scope: bool) -> bool {
        if let Some(directory) = self.excluded_subtree.as_ref() {
            if entry.path.as_path().starts_with(directory.as_path()) {
                return false;
            }
            self.excluded_subtree = None;
        }

        if !in_scope {
            if entry.is_directory() {
                self.excluded_subtree = Some(entry.path.clone());
            }
            return false;
        }

        true
    }

    async fn append_candidate(&mut self, entry: &Entry) -> Result<()> {
        self.journal
            .append(
                entry.path.as_path(),
                DeleteKind::Entry(entry.kind),
                entry.identity,
            )
            .await?;
        if entry.is_directory() {
            self.candidate_directories.push(CandidateDirectory {
                path: entry.path.clone(),
                protected: false,
            });
        }
        Ok(())
    }

    async fn protect_candidate_directories(&mut self) -> Result<()> {
        for candidate in &mut self.candidate_directories {
            if candidate.protected {
                continue;
            }
            self.journal
                .append(candidate.path.as_path(), DeleteKind::ProtectDirectory, None)
                .await?;
            candidate.protected = true;
            self.delete_candidates = checked_sub(self.delete_candidates, 1, "delete candidate")?;
        }
        Ok(())
    }
}

pub struct DeletePlan {
    policy: DeletePolicy,
    eligible_destination_entries: u64,
    delete_candidates: u64,
    replay: DeleteReplay,
}

impl DeletePlan {
    pub(crate) fn enforce_policy(&self) -> Result<()> {
        enforce_delete_policy(
            self.policy,
            self.eligible_destination_entries,
            self.delete_candidates,
        )
    }

    pub(crate) async fn retain_backups(&mut self, mut backups: BackupRetention) -> Result<()> {
        if backups.is_empty() {
            return Ok(());
        }
        let mut retained = 0;
        while let Some(action) = self.replay.next_action().await? {
            if backups.retains(&action).await? {
                retained = checked_add(retained, 1, "retained backup")?;
            }
        }
        self.rewind_actions().await?;
        // Transition-owned descendant cleanup also counts toward the limit but
        // is absent from this journal. Subtract only actually retained actions.
        self.delete_candidates = checked_sub(self.delete_candidates, retained, "delete candidate")?;
        self.replay.backups = backups;
        Ok(())
    }

    pub const fn eligible_destination_entries(&self) -> u64 {
        self.eligible_destination_entries
    }

    /// Number of entries that will actually be removed after protection markers
    /// are accounted for, not merely the number initially observed as
    /// destination-only.
    pub const fn delete_candidates(&self) -> u64 {
        self.delete_candidates
    }

    pub(super) async fn next_action(&mut self) -> Result<Option<DeleteAction>> {
        self.replay.next_action().await
    }

    pub(super) async fn rewind_actions(&mut self) -> Result<()> {
        self.replay.journal.rewind().await?;
        self.replay.protected_directories.clear();
        Ok(())
    }

    /// Replay the exact protected action set without consuming execution.
    pub async fn validate_actions<F, Fut, E>(
        &mut self,
        mut validate: F,
    ) -> std::result::Result<(), E>
    where
        F: FnMut(DeleteAction) -> Fut,
        Fut: std::future::Future<Output = std::result::Result<(), E>>,
        E: From<DeletePlanError>,
    {
        while let Some(action) = self.next_action().await? {
            validate(action).await?;
        }
        self.rewind_actions().await?;
        Ok(())
    }

    pub fn into_replay(self) -> DeleteReplay {
        self.replay
    }
}

/// Reverse/depth-safe replay of a completed delete plan.
///
/// Protection markers cancel candidate directory removal when a source-backed
/// or excluded descendant was observed during preflight. File-like descendants
/// remain independent candidates. The protection stack is bounded by active
/// directory nesting rather than total tree size.
pub struct DeleteReplay {
    journal: DeleteJournalReader,
    protected_directories: Vec<RelativePath>,
    backups: BackupRetention,
}

impl DeleteReplay {
    pub async fn next_action(&mut self) -> Result<Option<DeleteAction>> {
        while let Some(record) = self.journal.next().await? {
            let path = RelativePath::new(record.path)?;
            match record.kind {
                DeleteKind::ProtectDirectory => {
                    if !self.protected_directories.iter().any(|item| item == &path) {
                        self.protected_directories.push(path);
                    }
                }
                DeleteKind::Entry(kind) => {
                    if kind == EntryKind::Directory {
                        if let Some(index) = self
                            .protected_directories
                            .iter()
                            .rposition(|item| item == &path)
                        {
                            self.protected_directories.swap_remove(index);
                            continue;
                        }
                    }
                    let action = DeleteAction {
                        path,
                        kind,
                        identity: record.identity,
                    };
                    if !self.backups.retains(&action).await? {
                        return Ok(Some(action));
                    }
                }
            }
        }
        Ok(None)
    }
}

fn checked_add(value: u64, increment: u64, counter: &'static str) -> Result<u64> {
    value
        .checked_add(increment)
        .ok_or(DeletePlanError::CounterOverflow(counter))
}

fn checked_sub(value: u64, decrement: u64, counter: &'static str) -> Result<u64> {
    value
        .checked_sub(decrement)
        .ok_or(DeletePlanError::CounterUnderflow(counter))
}

#[cfg(test)]
mod tests {
    use super::super::domain::Timestamp;
    use super::*;
    use std::path::PathBuf;

    fn path(value: &str) -> RelativePath {
        RelativePath::new(PathBuf::from(value)).unwrap()
    }

    fn file(value: &str) -> Entry {
        Entry::file(path(value), 1, Timestamp::UNIX_EPOCH)
    }

    fn directory(value: &str) -> Entry {
        Entry::directory(path(value), Timestamp::UNIX_EPOCH)
    }

    fn policy() -> DeletePolicy {
        DeletePolicy {
            limit: DeleteLimit::Percentage(100),
            force: false,
        }
    }

    #[tokio::test]
    async fn validation_rewinds_exact_protected_actions() {
        let mut tracker = DeleteTracker::new(policy()).await.unwrap();
        tracker
            .observe_destination_only(&directory("parent"), true)
            .await
            .unwrap();
        tracker
            .observe_destination_only(&file("parent/deleted"), true)
            .await
            .unwrap();
        tracker
            .observe_destination_only(&file("parent/kept"), false)
            .await
            .unwrap();
        let mut plan = tracker.finish().await.unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let collected = seen.clone();
        plan.validate_actions::<_, _, DeletePlanError>(move |action| {
            collected.lock().unwrap().push(action);
            futures::future::ready(Ok(()))
        })
        .await
        .unwrap();
        let expected = seen.lock().unwrap().clone();
        assert_eq!(expected.len(), 1);
        assert_eq!(expected[0].path, path("parent/deleted"));
        let mut replay = plan.into_replay();
        assert_eq!(
            replay.next_action().await.unwrap(),
            Some(expected[0].clone())
        );
        assert_eq!(replay.next_action().await.unwrap(), None);
    }

    #[tokio::test]
    async fn replays_destination_only_subtree_child_before_parent() {
        let mut tracker = DeleteTracker::new(policy()).await.unwrap();
        tracker
            .observe_destination_only(&directory("parent"), true)
            .await
            .unwrap();
        tracker
            .observe_destination_only(&file("parent/file"), true)
            .await
            .unwrap();
        let plan = tracker.finish().await.unwrap();
        assert_eq!(plan.eligible_destination_entries(), 2);
        assert_eq!(plan.delete_candidates(), 2);

        let mut replay = plan.into_replay();
        assert_eq!(
            replay.next_action().await.unwrap(),
            Some(DeleteAction {
                path: path("parent/file"),
                kind: EntryKind::File,
                identity: None,
            })
        );
        assert_eq!(
            replay.next_action().await.unwrap(),
            Some(DeleteAction {
                path: path("parent"),
                kind: EntryKind::Directory,
                identity: None,
            })
        );
        assert_eq!(replay.next_action().await.unwrap(), None);
    }

    #[tokio::test]
    async fn preserves_entry_kind_and_identity_into_delete_action() {
        for kind in [EntryKind::File, EntryKind::Directory, EntryKind::Symlink] {
            let mut tracker = DeleteTracker::new(policy()).await.unwrap();
            let mut entry = file("target");
            let id = EntryIdentity::from_bytes([99; 32]);
            entry.kind = kind;
            entry.identity = Some(id);
            tracker
                .observe_destination_only(&entry, true)
                .await
                .unwrap();
            let mut replay = tracker.finish().await.unwrap().into_replay();
            assert_eq!(
                replay.next_action().await.unwrap(),
                Some(DeleteAction {
                    path: path("target"),
                    kind,
                    identity: Some(id),
                })
            );
            assert_eq!(replay.next_action().await.unwrap(), None);
        }
    }

    #[tokio::test]
    async fn matched_descendant_protects_parent_and_candidate_count() {
        let mut tracker = DeleteTracker::new(DeletePolicy {
            limit: DeleteLimit::Percentage(0),
            force: false,
        })
        .await
        .unwrap();
        tracker
            .observe_destination_only(&directory("parent"), true)
            .await
            .unwrap();
        tracker
            .observe_matched(&file("parent/keep"), true)
            .await
            .unwrap();
        let plan = tracker.finish().await.unwrap();
        assert_eq!(plan.delete_candidates(), 0);

        let mut replay = plan.into_replay();
        assert_eq!(replay.next_action().await.unwrap(), None);
    }

    #[tokio::test]
    async fn source_only_descendant_protects_candidate_parent() {
        let mut tracker = DeleteTracker::new(policy()).await.unwrap();
        tracker
            .observe_destination_only(&directory("parent"), true)
            .await
            .unwrap();
        tracker
            .observe_source_only(&file("parent/new"))
            .await
            .unwrap();
        let plan = tracker.finish().await.unwrap();
        assert_eq!(plan.delete_candidates(), 0);

        let mut replay = plan.into_replay();
        assert_eq!(replay.next_action().await.unwrap(), None);
    }

    #[tokio::test]
    async fn excluded_directory_protects_its_subtree_and_candidate_ancestor() {
        let mut tracker = DeleteTracker::new(policy()).await.unwrap();
        tracker
            .observe_destination_only(&directory("parent"), true)
            .await
            .unwrap();
        tracker
            .observe_destination_only(&directory("parent/excluded"), false)
            .await
            .unwrap();
        tracker
            .observe_destination_only(&file("parent/excluded/file"), true)
            .await
            .unwrap();
        let plan = tracker.finish().await.unwrap();
        assert_eq!(plan.eligible_destination_entries(), 1);
        assert_eq!(plan.delete_candidates(), 0);

        let mut replay = plan.into_replay();
        assert_eq!(replay.next_action().await.unwrap(), None);
    }

    #[tokio::test]
    async fn threshold_is_checked_before_replay() {
        let mut tracker = DeleteTracker::new(DeletePolicy {
            limit: DeleteLimit::Percentage(49),
            force: false,
        })
        .await
        .unwrap();
        tracker
            .observe_destination_only(&file("remove"), true)
            .await
            .unwrap();
        tracker.observe_matched(&file("keep"), true).await.unwrap();

        assert!(matches!(
            tracker.finish().await,
            Err(DeletePlanError::ThresholdExceeded {
                eligible_destination_entries: 2,
                delete_candidates: 1,
                threshold: 49,
            })
        ));
    }

    #[tokio::test]
    async fn count_limit_uses_final_protected_candidate_count() {
        let mut tracker = DeleteTracker::new(DeletePolicy {
            limit: DeleteLimit::Count(0),
            force: false,
        })
        .await
        .unwrap();
        tracker
            .observe_destination_only(&directory("parent"), true)
            .await
            .unwrap();
        tracker
            .observe_destination_only(&directory("parent/excluded"), false)
            .await
            .unwrap();
        let plan = tracker.finish().await.unwrap();
        assert_eq!(plan.delete_candidates(), 0);
    }

    #[tokio::test]
    async fn count_limit_rejects_exact_excess_before_replay() {
        let mut tracker = DeleteTracker::new(DeletePolicy {
            limit: DeleteLimit::Count(1),
            force: false,
        })
        .await
        .unwrap();
        tracker
            .observe_destination_only(&file("first"), true)
            .await
            .unwrap();
        tracker
            .observe_destination_only(&file("second"), true)
            .await
            .unwrap();
        assert!(matches!(
            tracker.finish().await,
            Err(DeletePlanError::CountExceeded {
                delete_candidates: 2,
                limit: 1,
            })
        ));
    }

    #[tokio::test]
    async fn backup_retention_preserves_transition_owned_cleanup_counts() {
        let mut tracker = DeleteTracker::new(DeletePolicy {
            limit: DeleteLimit::Count(1),
            force: false,
        })
        .await
        .unwrap();
        tracker
            .observe_destination_only(&file("ordinary"), true)
            .await
            .unwrap();
        tracker
            .observe_replaced_directory_descendant(&file("transition/child"))
            .await
            .unwrap();
        let mut plan = tracker.finish_for_preflight().await.unwrap();
        let mut backups = BackupRetention::default();
        backups.record(path("unrelated/backup~")).await.unwrap();
        plan.retain_backups(backups).await.unwrap();
        assert!(matches!(
            plan.enforce_policy(),
            Err(DeletePlanError::CountExceeded {
                delete_candidates: 2,
                limit: 1,
            })
        ));
    }

    #[tokio::test]
    async fn force_bypasses_limit() {
        let mut tracker = DeleteTracker::new(DeletePolicy {
            limit: DeleteLimit::Count(1),
            force: true,
        })
        .await
        .unwrap();
        tracker
            .observe_destination_only(&file("remove"), true)
            .await
            .unwrap();
        tracker
            .observe_destination_only(&file("remove-too"), true)
            .await
            .unwrap();
        assert!(tracker.finish().await.is_ok());
    }

    #[tokio::test]
    async fn replaced_directory_descendants_count_toward_limit_without_journal_replay() {
        let mut tracker = DeleteTracker::new(DeletePolicy {
            limit: DeleteLimit::Count(1),
            force: false,
        })
        .await
        .unwrap();

        // One normal destination-only file
        tracker
            .observe_destination_only(&file("old_root_file"), true)
            .await
            .unwrap();

        // Replaced directory descendant: counts as a second candidate, exceeding limit of 1
        tracker
            .observe_replaced_directory_descendant(&file("replaced_dir/child"))
            .await
            .unwrap();

        assert!(matches!(
            tracker.finish().await,
            Err(DeletePlanError::CountExceeded {
                delete_candidates: 2,
                limit: 1,
            })
        ));

        // When within limit, verify that the journal only replays the ordinary candidate
        let mut tracker = DeleteTracker::new(policy()).await.unwrap();
        tracker
            .observe_destination_only(&file("ordinary_delete"), true)
            .await
            .unwrap();
        tracker
            .observe_replaced_directory_descendant(&file("replaced_dir/child"))
            .await
            .unwrap();
        let plan = tracker.finish().await.unwrap();
        assert_eq!(plan.delete_candidates(), 2);
        assert_eq!(plan.eligible_destination_entries(), 2);

        let mut replay = plan.replay;
        let mut actions = Vec::new();
        while let Some(action) = replay.next_action().await.unwrap() {
            actions.push(action);
        }
        // Only ordinary_delete should be present in journal replay; replaced_dir/child is not
        assert_eq!(actions.len(), 1);
        assert_eq!(
            actions[0].path.as_path(),
            std::path::Path::new("ordinary_delete")
        );
    }
}
