use crate::engine::delete_plan::DeleteAction;
use crate::engine::delete_plan::{DeletePlan, DeletePlanError, DeletePolicy, DeleteTracker};
use crate::engine::domain::{Entry, EntryKind, RelativePath, RemovalOutcome, SyncOp};
use crate::engine::finalize_journal::{
    DirectoryTarget, FinalizeJournal, FinalizeJournalError, FinalizeJournalReader, FinalizeMetadata,
};
use crate::engine::namespace::NamespaceQualification;
use crate::engine::plan_journal::{PlanJournal, PlanJournalError, PlanJournalReader};
use crate::engine::planner::{
    finish_content_comparison, plan_entry, ComparisonPolicy, PlanDecision,
};
use crate::engine::reconcile::{EngineError, EntryStream, OrderedReconciler, ReconcileItem};

use crate::engine::planner::ExecutionPolicy;
use crate::engine::work::WorkItem;
use crate::engine::work::{TransferSummary, WorkResult};
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
mod workers;
use workers::{dispatch_batch, DirectoryPool, WorkerSet as JoinSet};

#[derive(Debug, thiserror::Error)]
pub enum ControllerError {
    #[error(transparent)]
    Reconcile(#[from] EngineError),

    #[error(transparent)]
    DeletePlan(#[from] DeletePlanError),

    #[error(transparent)]
    PlanJournal(#[from] PlanJournalError),

    #[error(transparent)]
    FinalizeJournal(#[from] FinalizeJournalError),

    #[error(transparent)]
    HardlinkPreflight(#[from] crate::engine::hardlink_preflight::HardlinkPreflightError),

    #[error(transparent)]
    Namespace(#[from] crate::engine::namespace::NamespacePreflightError),

    #[error(transparent)]
    HardlinkGroup(#[from] crate::engine::hardlink_runtime::GroupError),

    #[error("sync {phase} failed: {source}")]
    Backend {
        phase: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("sync cancelled after {removed_sources} confirmed SOURCE unlinks; admitted native effects may have committed")]
    Cancelled { removed_sources: u64 },

    #[error(
        "interrupt listener failed after {removed_sources} confirmed SOURCE unlinks: {source}"
    )]
    InterruptListener {
        removed_sources: u64,
        #[source]
        source: std::io::Error,
    },

    #[error("sync controller is single-use")]
    AlreadyStarted,

    #[error("{operation}; owned work drain/cleanup also failed: {source}")]
    OwnedDrain {
        operation: Box<ControllerError>,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    /// Both operations have returned after their endpoint-owned cleanup. This
    /// is not evidence that cleanup failed; each typed result retains that fact.
    #[error("{operation}; joined sibling operation also failed: {sibling}")]
    JoinedOperations {
        #[source]
        operation: Box<ControllerError>,
        sibling: Box<ControllerError>,
    },

    #[error(
        "{operation}; {transfers} additional transfer(s) completed while draining admitted workers"
    )]
    CompletedDuringDrain {
        #[source]
        operation: Box<ControllerError>,
        transfers: usize,
    },

    #[error("metadata preservation requires Unix mode metadata for {0}")]
    MissingPreservedMode(RelativePath),

    #[error("committed directory finalization failed for {path}: {source}")]
    CommittedDirectoryFinalization {
        path: RelativePath,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("directory observation is missing for {0}")]
    MissingDirectoryIdentity(RelativePath),

    #[error("invalid directory preparation receipt for {0}")]
    InvalidDirectoryReceipt(RelativePath),

    #[error("content comparison was not supplied for {0}")]
    UnsupportedContentComparison(RelativePath),

    #[error(
        "unsupported type transition at '{path}': a {source_kind:?} cannot transactionally replace a {destination_kind:?}"
    )]
    UnsupportedTypeTransition {
        path: RelativePath,
        source_kind: crate::engine::domain::EntryKind,
        destination_kind: crate::engine::domain::EntryKind,
    },

    #[error(
        "unsupported type transition at '{path}': discarding a non-empty directory ({discarded_entries} entries) requires --delete"
    )]
    NonEmptyDirectoryReplacementRequiresDelete {
        path: RelativePath,
        discarded_entries: u64,
    },

    #[error(
        "unsupported type transition at '{path}': directory contains protected or excluded entry '{descendant}'"
    )]
    CannotReplaceDirectoryWithProtectedDescendant {
        path: RelativePath,
        descendant: RelativePath,
    },

    #[error("unsupported type transition at '{path}': non-empty directory replacement ({discarded_entries} entries) requires identity-bearing descendant cleanup authorization, which is not implemented")]
    NonEmptyDirectoryReplacementUnsupported {
        path: RelativePath,
        discarded_entries: u64,
    },

    #[error("preflight failed ({operation}) and scan draining failed ({drain})")]
    PreflightDrain {
        operation: Box<ControllerError>,
        drain: EngineError,
    },

    #[error("sync worker failed: {0}")]
    Worker(String),

    #[error("sync {0} counter overflow")]
    CounterOverflow(&'static str),
}

pub type Result<T> = std::result::Result<T, ControllerError>;

impl ControllerError {
    pub fn backend(
        phase: &'static str,
        error: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::Backend {
            phase,
            source: Box::new(error),
        }
    }
}

/// Disk-backed semantic result of a complete no-mutation ordered merge.
///
/// Source-backed semantic work, requested directory final metadata, and exact
/// destination-only deletion candidates are derived from the same ordered stream.
/// Returning this value means the
/// whole merge completed and any enabled deletion threshold passed without
/// mutating either endpoint.
pub struct SyncPlan {
    reader: PlanJournalReader,
    hardlinks: HardlinkPreflight,
    finalize: FinalizeJournalReader,
    semantic_summary: SyncSummary,
    has_directory_operations: bool,
    first_create: Option<RelativePath>,
    operations: u64,
    delete: Option<DeletePlan>,
    execution_policy: ExecutionPolicy,
}

enum HardlinkPreflight {
    NotRequested,
    Failed,
    Ready(crate::engine::hardlink_preflight::HardlinkCatalogue),
}

impl HardlinkPreflight {
    async fn revalidate(&mut self, reader: &PlanJournalReader) -> Result<()> {
        match self {
            Self::NotRequested => Ok(()),
            Self::Failed => Err(ControllerError::HardlinkPreflight(
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "incomplete hardlink preflight",
                )
                .into(),
            )),
            Self::Ready(catalogue) => {
                catalogue.revalidate(reader).await?;
                Ok(())
            }
        }
    }
}

impl SyncPlan {
    /// Validate backend-specific visible effects after the complete semantic
    /// plan, before any execution. Replay stays bounded and retains the plan.
    pub async fn validate_operations<F, Fut>(&mut self, mut validate: F) -> Result<()>
    where
        F: FnMut(SyncOp) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        while let Some(operation) = self.reader.next().await? {
            validate(operation).await?;
        }
        self.reader.rewind()?;
        Ok(())
    }

    /// Reject unsupported original SOURCE binding/removal combinations before
    /// any destination work, including parent acquisition, backup and setters.
    /// Replaying this plan is read-only; late completion and unlink gates remain.
    pub async fn validate_source_removal_support(
        &mut self,
        source: &crate::endpoint::source_root::SourceRoot,
    ) -> Result<()> {
        let rooted = source.rooted();
        self.validate_operations(|operation| {
            let rooted = rooted.clone();
            async move {
                if matches!(operation, SyncOp::Skip { .. }) || operation.source().is_directory() {
                    return Ok(());
                }
                let path = operation.source().path.clone();
                tokio::task::spawn_blocking(move || {
                    rooted.check_source_removal_support_blocking(&path)
                })
                .await
                .map_err(|error| ControllerError::Worker(error.to_string()))?
                .map_err(|error| ControllerError::backend("SOURCE removal preflight", error))
            }
        })
        .await
    }

    /// Record complete selection for whole-group execution. Byte disposition is
    /// chosen once by the group, rather than frozen independently per member.
    pub async fn seal_hardlink_membership(&mut self) -> Result<()> {
        if matches!(self.hardlinks, HardlinkPreflight::Failed) {
            return self.hardlinks.revalidate(&self.reader).await;
        }
        self.reader.rewind()?;
        self.hardlinks = HardlinkPreflight::Failed;
        let mut membership = crate::engine::hardlink_preflight::HardlinkCommitments::default();
        while let Some(record) = self.reader.next_record().await? {
            membership.collect(record).await?;
        }
        self.reader.rewind()?;
        let mut catalogue = membership.seal().await?;
        catalogue.revalidate(&self.reader).await?;
        self.hardlinks = HardlinkPreflight::Ready(catalogue);
        Ok(())
    }

    pub const fn operations(&self) -> u64 {
        self.operations
    }

    pub fn eligible_destination_entries(&self) -> u64 {
        self.delete
            .as_ref()
            .map_or(0, DeletePlan::eligible_destination_entries)
    }

    pub fn delete_candidates(&self) -> u64 {
        self.delete
            .as_ref()
            .map_or(0, DeletePlan::delete_candidates)
    }
}

impl std::fmt::Debug for SyncPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncPlan")
            .field("operations", &self.operations)
            .field(
                "hardlink_membership",
                &match &self.hardlinks {
                    HardlinkPreflight::Ready(catalogue) => {
                        Some((catalogue.groups(), catalogue.member_count()))
                    }
                    _ => None,
                },
            )
            .field(
                "eligible_destination_entries",
                &self.eligible_destination_entries(),
            )
            .field("delete_candidates", &self.delete_candidates())
            .finish()
    }
}

/// Complete the source/destination merge without mutating either endpoint and
/// spool semantic planner output plus any exact delete plan to disk.
///
/// `delete_in_scope` is evaluated only when deletion is enabled. Keeping scope
/// policy at this boundary lets excluded destination subtrees protect candidate
/// ancestors while the engine retains ownership of exact counting and replay.
/// `qualification` owns the original containing-directory observations for
/// namespace rules; it is sealed only after collision proof and scan drain.
pub async fn preflight_sync(
    source: EntryStream,
    destination: EntryStream,
    policy: ComparisonPolicy,
    delete_policy: Option<DeletePolicy>,
    namespace: crate::engine::namespace::NamespacePreflight<'_>,
    delete_in_scope: impl FnMut(&Entry) -> bool,
) -> Result<SyncPlan> {
    preflight_sync_scoped(
        source,
        destination,
        policy,
        delete_policy,
        namespace,
        |_| true,
        delete_in_scope,
    )
    .await
}

/// Complete remote-push preflight while independently controlling semantic work
/// and deletion scope.
///
/// `plan_in_scope` is evaluated for every source-backed entry. Entries outside
/// semantic scope remain visible to deletion tracking, so a selection rule can
/// suppress transfer work without making existing destination content appear
/// source-absent. `delete_in_scope` continues to define which destination entries
/// may participate in deletion.
pub async fn preflight_sync_scoped(
    source: EntryStream,
    destination: EntryStream,
    policy: ComparisonPolicy,
    delete_policy: Option<DeletePolicy>,
    namespace: crate::engine::namespace::NamespacePreflight<'_>,
    plan_in_scope: impl FnMut(&Entry) -> bool,
    mut delete_in_scope: impl FnMut(&Entry) -> bool,
) -> Result<SyncPlan> {
    preflight_sync_scoped_with_content(
        OrderedReconciler::new(source, destination),
        policy,
        delete_policy,
        namespace,
        plan_in_scope,
        |entry| futures::future::ready(Ok(delete_in_scope(entry))),
        |source, _destination| async move {
            Err::<bool, _>(ControllerError::UnsupportedContentComparison(source.path))
        },
    )
    .await
}

fn is_descendant_of(path: &RelativePath, ancestor: &RelativePath) -> bool {
    path.as_path() != ancestor.as_path() && path.as_path().starts_with(ancestor.as_path())
}

/// Complete remote-push preflight with asynchronous content comparison
/// for planner decisions that cannot be resolved from scan metadata.
///
/// Content comparison and deletion-scope futures run while the controller is
/// still in the no-mutation phase. A failure therefore prevents a plan,
/// delete replay, and all namespace or file mutations.
pub async fn preflight_sync_scoped_with_content<F, Fut, D, DFut>(
    reconciler: OrderedReconciler,
    policy: ComparisonPolicy,
    delete_policy: Option<DeletePolicy>,
    namespace: crate::engine::namespace::NamespacePreflight<'_>,
    plan_in_scope: impl FnMut(&Entry) -> bool,
    delete_in_scope: D,
    compare_content: F,
) -> Result<SyncPlan>
where
    F: FnMut(Entry, Entry) -> Fut,
    Fut: Future<Output = Result<bool>>,
    D: FnMut(&Entry) -> DFut,
    DFut: Future<Output = Result<bool>>,
{
    preflight_with_options(
        reconciler,
        PlanOptions {
            comparison: policy,
            delete: delete_policy,
            retain_unchanged_leaves: true,
        },
        namespace,
        plan_in_scope,
        delete_in_scope,
        compare_content,
    )
    .await
}

pub struct PlanOptions {
    pub comparison: ComparisonPolicy,
    pub delete: Option<DeletePolicy>,
    /// Required for preview, optional metadata work, hardlink groups and
    /// source retirement. Counts always include these semantic operations.
    pub retain_unchanged_leaves: bool,
}

pub async fn preflight_with_options<F, Fut, D, DFut>(
    mut reconciler: OrderedReconciler,
    options: PlanOptions,
    namespace: crate::engine::namespace::NamespacePreflight<'_>,
    plan_in_scope: impl FnMut(&Entry) -> bool,
    delete_in_scope: D,
    compare_content: F,
) -> Result<SyncPlan>
where
    F: FnMut(Entry, Entry) -> Fut,
    Fut: Future<Output = Result<bool>>,
    D: FnMut(&Entry) -> DFut,
    DFut: Future<Output = Result<bool>>,
{
    let result = collect_preflight_plan(
        &mut reconciler,
        options,
        &namespace,
        plan_in_scope,
        delete_in_scope,
        compare_content,
    )
    .await;
    let drained = reconciler.close().await;
    match (result, drained) {
        (Err(operation), Err(drain)) => Err(ControllerError::PreflightDrain {
            operation: Box::new(operation),
            drain,
        }),
        (Err(operation), _) => Err(operation),
        (_, Err(drain)) => Err(drain.into()),
        (Ok((plan, detector)), Ok(())) => {
            backup_preflight::complete(plan, detector, &namespace).await
        }
    }
}

mod backup_preflight;

async fn collect_preflight_plan<F, Fut, D, DFut>(
    reconciler: &mut OrderedReconciler,
    options: PlanOptions,
    namespace: &crate::engine::namespace::NamespacePreflight<'_>,
    mut plan_in_scope: impl FnMut(&Entry) -> bool,
    mut delete_in_scope: D,
    mut compare_content: F,
) -> Result<(
    SyncPlan,
    crate::engine::namespace::NamespaceCollisionDetector,
)>
where
    F: FnMut(Entry, Entry) -> Fut,
    Fut: Future<Output = Result<bool>>,
    D: FnMut(&Entry) -> DFut,
    DFut: Future<Output = Result<bool>>,
{
    let PlanOptions {
        comparison: policy,
        delete: delete_policy,
        retain_unchanged_leaves,
    } = options;
    reconciler
        .capture_inputs(policy.mode == crate::engine::planner::ComparisonMode::Checksum)
        .await?;
    let qualification = namespace.destination;
    let mut journal = PlanJournal::buffered();
    let mut finalize = FinalizeJournal::new().await?;
    let execution_policy = ExecutionPolicy {
        preserve_permissions: policy.preserve_permissions,
        preserve_times: policy.preserve_times,
    };
    let mut delete = match delete_policy {
        Some(policy) => Some(DeleteTracker::new(policy).await?),
        None => None,
    };
    let mut collision_detector = crate::engine::namespace::NamespaceCollisionDetector::new();
    let mut operations = 0_u64;
    let mut semantic_summary = SyncSummary::default();
    let mut has_directory_operations = false;
    let mut first_create = None;
    let mut active_replaced_dir: Option<(RelativePath, u64)> = None;
    let mut unsupported_nonempty = None;
    // Unchanged directories with no optional preservation (xattrs/ACL/flags)
    // only need finalization if a descendant is mutated. Track clean ancestors
    // in O(depth) memory and flush them in preorder upon the first mutation.
    let mut clean_dirs: Vec<(SyncOp, Option<FinalizeMetadata>)> = Vec::new();

    while let Some(item) = reconciler.next().await? {
        let entry = match &item {
            ReconcileItem::SourceOnly { source, .. } | ReconcileItem::Matched { source, .. } => {
                source
            }
            ReconcileItem::DestinationOnly(destination) => destination,
        };
        reconciler.observe_comparison(entry.path.as_path());
        let item_path = match &item {
            ReconcileItem::SourceOnly {
                destination_path, ..
            } => destination_path,
            ReconcileItem::Matched { destination, .. } => &destination.path,
            ReconcileItem::DestinationOnly(destination) => &destination.path,
        };
        while clean_dirs
            .last()
            .is_some_and(|(op, _)| !is_descendant_of(item_path, op.path()))
        {
            clean_dirs.pop();
        }

        if let Some((replaced_path, _)) = &active_replaced_dir {
            if !is_descendant_of(item_path, replaced_path) {
                if let Some((path, count)) = active_replaced_dir.take() {
                    if count > 0 && delete.is_none() {
                        return Err(
                            ControllerError::NonEmptyDirectoryReplacementRequiresDelete {
                                path,
                                discarded_entries: count,
                            },
                        );
                    }
                    if count > 0 {
                        unsupported_nonempty.get_or_insert((path, count));
                    }
                }
            }
        }

        if let Some((replaced_path, discarded_count)) = &mut active_replaced_dir {
            match item {
                ReconcileItem::DestinationOnly(destination) => {
                    let in_scope = delete_in_scope(&destination).await?;
                    if !in_scope {
                        return Err(
                            ControllerError::CannotReplaceDirectoryWithProtectedDescendant {
                                path: replaced_path.clone(),
                                descendant: destination.path,
                            },
                        );
                    }
                    *discarded_count = checked_add(*discarded_count, 1, "discarded descendant")?;
                    if let Some(delete) = &mut delete {
                        delete
                            .observe_replaced_directory_descendant(&destination)
                            .await?;
                    }
                    collision_detector
                        .record(&destination.path, qualification)
                        .await?;
                    continue;
                }
                ReconcileItem::SourceOnly { source, .. }
                | ReconcileItem::Matched { source, .. } => {
                    return Err(ControllerError::UnsupportedTypeTransition {
                        path: source.path,
                        source_kind: source.kind,
                        destination_kind: crate::engine::domain::EntryKind::Directory,
                    });
                }
            }
        }

        let mut pending_dir_finalize: Option<FinalizeMetadata> = None;
        let decision = match item {
            ReconcileItem::SourceOnly {
                source,
                destination_path,
            } => {
                if let Some(delete) = &mut delete {
                    delete.observe_source_only(&source).await?;
                }
                if !plan_in_scope(&source) {
                    continue;
                }
                collision_detector
                    .record(&destination_path, qualification)
                    .await?;
                if !policy.existing_only {
                    if source.is_directory() {
                        qualification
                            .qualify(crate::engine::namespace::NamespaceParent::Directory(
                                destination_path.clone(),
                            ))
                            .await?;
                    }
                    pending_dir_finalize =
                        directory_finalize_metadata(&source, None, &destination_path, policy)?;
                }
                plan_entry(source, None, destination_path, policy)
            }
            ReconcileItem::Matched {
                source,
                destination,
            } => {
                if let Some(delete) = &mut delete {
                    let in_scope = delete_in_scope(&destination).await?;
                    delete.observe_matched(&destination, in_scope).await?;
                }
                // Kept destination names still constrain selected siblings even
                // when their matched SOURCE is outside semantic work scope.
                collision_detector
                    .record(&destination.path, qualification)
                    .await?;
                if !plan_in_scope(&source) {
                    continue;
                }
                if source.is_directory() && destination.is_directory() {
                    qualification
                        .qualify(crate::engine::namespace::NamespaceParent::Directory(
                            destination.path.clone(),
                        ))
                        .await?;
                }
                pending_dir_finalize = directory_finalize_metadata(
                    &source,
                    Some(&destination),
                    &destination.path,
                    policy,
                )?;
                let destination_path = destination.path.clone();
                plan_entry(source, Some(destination), destination_path, policy)
            }
            ReconcileItem::DestinationOnly(destination) => {
                if let Some(delete) = &mut delete {
                    let in_scope = delete_in_scope(&destination).await?;
                    delete
                        .observe_destination_only(&destination, in_scope)
                        .await?;
                    if in_scope && !clean_dirs.is_empty() {
                        for (dir_op, dir_meta) in clean_dirs.drain(..) {
                            has_directory_operations = true;
                            if let Some(meta) = dir_meta {
                                finalize.append(&meta).await?;
                            }
                            journal.append(&dir_op).await?;
                        }
                    }
                }
                collision_detector
                    .record(&destination.path, qualification)
                    .await?;
                continue;
            }
        };
        let operation = match decision {
            PlanDecision::Ready(operation) => operation,
            PlanDecision::NeedContentComparison {
                source,
                destination,
            } => {
                let contents_equal = compare_content(source.clone(), destination.clone()).await?;
                finish_content_comparison(source, destination, contents_equal, policy)
            }
        };
        if let SyncOp::Replace {
            source,
            destination,
        } = &operation
        {
            if source.is_directory() {
                return Err(ControllerError::UnsupportedTypeTransition {
                    path: source.path.clone(),
                    source_kind: source.kind,
                    destination_kind: destination.kind,
                });
            }
            if destination.is_directory() {
                // A leaf observation does not contain descendant deletion or
                // protection proof. Never infer an empty target from that EOF.
                if reconciler.is_selected_leaf() {
                    return Err(ControllerError::UnsupportedTypeTransition {
                        path: destination.path.clone(),
                        source_kind: source.kind,
                        destination_kind: destination.kind,
                    });
                }
                if !delete_in_scope(destination).await? {
                    return Err(
                        ControllerError::CannotReplaceDirectoryWithProtectedDescendant {
                            path: destination.path.clone(),
                            descendant: destination.path.clone(),
                        },
                    );
                }
                active_replaced_dir = Some((destination.path.clone(), 0));
            }
        }
        if first_create.is_none() && matches!(operation, SyncOp::Create { .. }) {
            first_create = Some(operation.path().clone());
        }
        record_semantic_operation(&mut semantic_summary, &operation)?;
        operations = checked_add(operations, 1, "operation")?;
        let is_unchanged = matches!(operation, SyncOp::Unchanged { .. });
        let is_skip = matches!(operation, SyncOp::Skip { .. });
        if !retain_unchanged_leaves && operation.source().is_directory() && is_unchanged {
            // Defer unchanged existing directory until a descendant mutates it.
            clean_dirs.push((operation, pending_dir_finalize));
            continue;
        }
        if !is_unchanged && !is_skip && !clean_dirs.is_empty() {
            for (dir_op, dir_meta) in clean_dirs.drain(..) {
                has_directory_operations = true;
                if let Some(meta) = dir_meta {
                    finalize.append(&meta).await?;
                }
                journal.append(&dir_op).await?;
            }
        }
        if let Some(meta) = pending_dir_finalize {
            finalize.append(&meta).await?;
        }
        has_directory_operations |= operation.source().is_directory();
        // Both names already participated in collision checking. Execution
        // needs neither the unchanged leaf nor a placeholder journal record.
        if retain_unchanged_leaves || operation.source().is_directory() || !is_unchanged {
            journal.append(&operation).await?;
        }
    }

    if let Some((path, count)) = active_replaced_dir.take() {
        if count > 0 && delete.is_none() {
            return Err(
                ControllerError::NonEmptyDirectoryReplacementRequiresDelete {
                    path,
                    discarded_entries: count,
                },
            );
        }
        if count > 0 {
            unsupported_nonempty.get_or_insert((path, count));
        }
    }

    // Alias proof completes with the rest of preflight: no mutation may run
    // before both the collision check and the delete threshold have passed.
    let delete = match delete {
        Some(delete) => Some(if namespace.backup.is_some() {
            delete.finish_for_preflight().await?
        } else {
            delete.finish().await?
        }),
        None => None,
    };
    // Counting, threshold and protected-descendant validation above remain
    // authoritative. A path-only subtree sweep cannot consume that authority:
    // until descendant identities reach cleanup, refuse before any execution.
    if let Some((path, discarded_entries)) = unsupported_nonempty {
        return Err(ControllerError::NonEmptyDirectoryReplacementUnsupported {
            path,
            discarded_entries,
        });
    }
    Ok((
        SyncPlan {
            reader: journal.seal().await?,
            hardlinks: HardlinkPreflight::NotRequested,
            finalize: finalize.seal().await?,
            semantic_summary,
            has_directory_operations,
            first_create,
            operations,
            delete,
            execution_policy,
        },
        collision_detector,
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SyncPreview {
    pub planned_operations: u64,
    pub delete_candidates: u64,
    pub files_created: u64,
    pub files_updated: u64,
    pub files_skipped: u64,
    pub dirs_created: u64,
    pub symlinks_created: u64,
    pub bytes_to_create: u64,
    pub bytes_to_update: u64,
}

/// One planned deletion surfaced to `--diff` dry-run detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewDelete {
    pub path: RelativePath,
    pub is_directory: bool,
}

/// Consume a completed remote-push plan without executing endpoint mutations.
///
/// Dry-run uses the exact same full-tree preflight as execution, including
/// deletion protection and threshold checks, then reads only the disk-backed
/// semantic journal. Dropping the finalize journals performs no remote
/// operations.
///
/// `diff_detail` optionally receives one line per planned operation and one
/// per delete candidate, the `--diff` byte-accounting view (`Would create:
/// path (size)`).
pub async fn preview_sync(
    plan: SyncPlan,
    mut diff_detail: impl FnMut(PreviewOp),
) -> Result<SyncPreview> {
    let SyncPlan {
        mut reader,
        mut hardlinks,
        operations,
        delete,
        ..
    } = plan;
    hardlinks.revalidate(&reader).await?;
    let mut preview = SyncPreview {
        planned_operations: operations,
        delete_candidates: delete.as_ref().map_or(0, DeletePlan::delete_candidates),
        ..SyncPreview::default()
    };

    while let Some(operation) = reader.next().await? {
        diff_detail(PreviewOp::Operation(&operation));
        record_preview_operation(&mut preview, &operation)?;
    }
    if let Some(delete) = delete {
        let mut replay = delete.into_replay();
        while let Some(action) = replay.next_action().await? {
            diff_detail(PreviewOp::Delete(PreviewDelete {
                path: action.path,
                is_directory: action.kind == EntryKind::Directory,
            }));
        }
    }
    Ok(preview)
}

/// A `--diff` dry-run detail item: a planned transfer operation or a planned
/// deletion.
pub enum PreviewOp<'a> {
    Operation(&'a SyncOp),
    Delete(PreviewDelete),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SyncSummary {
    pub planned_operations: u64,
    pub main_operations: u64,
    pub delete_candidates: u64,
    pub deleted_entries: u64,
    pub finalized_metadata: u64,
    pub removed_sources: u64,
    pub files_transferred: u64,
    pub files_created: u64,
    pub files_updated: u64,
    pub files_skipped: u64,
    pub dirs_created: u64,
    pub symlinks_created: u64,
    pub delta_files: u64,
    pub literal_bytes: u64,
    pub reused_bytes: u64,
}

/// Native workers return unstarted exceptions to the ordinary async executor.
#[doc(hidden)]
pub enum DirectoryBatchResult<A, E> {
    Completed(std::result::Result<WorkResult, E>),
    Fallback(WorkItem<A>),
}

/// Executor interface shared by every v3 direction. The controller owns the
/// safety ordering — preorder directories, bounded concurrent leaves,
/// reverse-order deletes, reverse-order finalize — and executors own
/// per-item admission and the concrete mutation/fetch. LOCAL/PUSH executors
/// own one deferred SOURCE journal; PULL has no local SOURCE removal phase.
pub trait SyncPlanExecutor: Send + Sync + 'static {
    type Action: Send + 'static;
    type Error: std::error::Error + Send + Sync + 'static;

    /// Nonblocking run-only cutoff for normal completion. Close run-owned native
    /// admission and deferred local SOURCE unlink without revoking read authority
    /// or closing a reusable transport session.
    fn close_mutation_admission(&self) {}

    /// Failure/cancellation cutoff also closes endpoint/session admission and
    /// wakes protocol waits. This does not mark the controller as cancelled.
    /// Native work remains owned and joined, never arbitrarily aborted.
    fn cancel_mutations(&self) {
        self.close_mutation_admission();
    }

    fn lower(
        &self,
        op: SyncOp,
        policy: ExecutionPolicy,
    ) -> std::result::Result<Option<WorkItem<Self::Action>>, Self::Error>;
    fn is_directory_action(&self, action: &Self::Action) -> bool;

    /// Both source and destination parents form the batch key (selected leaf
    /// operands can have different names). None uses the ordinary executor.
    fn directory_batch_key<'a>(
        &self,
        _action: &'a Self::Action,
    ) -> Option<(&'a std::path::Path, &'a std::path::Path)> {
        None
    }
    fn execute_directory_batch_blocking(
        &self,
        items: Vec<WorkItem<Self::Action>>,
        _runtime: &tokio::runtime::Handle,
    ) -> Vec<DirectoryBatchResult<Self::Action, Self::Error>> {
        items
            .into_iter()
            .map(DirectoryBatchResult::Fallback)
            .collect()
    }

    /// Completed preflight selected the first Create. Initial permanent root
    /// acquisition belongs to the retained execution owner, not its caller.
    fn prepare_destination_for_create(
        &self,
        _create: &RelativePath,
    ) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send {
        async { Ok(()) }
    }

    fn supports_whole_hardlink_groups(&self) -> bool {
        false
    }

    fn execute_hardlink_group(
        &self,
        _group: &mut crate::engine::hardlink_runtime::HardlinkGroupPlan<'_>,
        _policy: ExecutionPolicy,
    ) -> impl Future<Output = std::result::Result<Option<()>, Self::Error>> + Send {
        async { Ok(None) }
    }

    fn execute(
        &self,
        item: WorkItem<Self::Action>,
    ) -> impl Future<Output = std::result::Result<WorkResult, Self::Error>> + Send;
    fn drain_staging(&self) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send {
        async { Ok(()) }
    }

    fn execute_delete(
        &self,
        action: DeleteAction,
    ) -> impl Future<Output = std::result::Result<RemovalOutcome, Self::Error>> + Send;
    fn execute_finalize(
        &self,
        metadata: FinalizeMetadata,
    ) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send;
    fn finish_deferred_source_removals(
        &self,
    ) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send;
    /// Close eligibility, join retained native work and return the journal's
    /// run-wide confirmed unlink count, including successful replay.
    fn close_source_removals(
        &self,
    ) -> impl Future<Output = std::result::Result<u64, Self::Error>> + Send;
    fn remove_unchanged_source(
        &self,
        source: &Entry,
        destination: &Entry,
        policy: ExecutionPolicy,
    ) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send;
}

/// Executes one preflighted v3 sync with bounded task fan-out.
///
/// An authenticated first pass prepares every directory in preorder; the
/// second pass executes leaves. This lets contiguous hardlink work span parents
/// without trying to publish into a directory not prepared yet. Independent
/// leaf work may run concurrently, but at most
/// `max_in_flight` worker futures exist even before scheduler admission. All
/// directory metadata is preflighted into a reverse journal and replayed
/// child-before-parent only after main work and reverse deletes complete.
pub struct SyncController<E: SyncPlanExecutor> {
    executor: Arc<E>,
    max_in_flight: NonZeroUsize,
    cancelled: Arc<AtomicBool>,
    run: tokio::sync::Mutex<ControllerRun>,
}

#[derive(Default)]
struct ControllerRun {
    started: bool,
    worker: Option<tokio::task::JoinHandle<Result<SyncSummary>>>,
}

struct ExecutionCancellation<'a, E: SyncPlanExecutor> {
    controller: &'a SyncController<E>,
    armed: bool,
}

impl<E: SyncPlanExecutor> Drop for ExecutionCancellation<'_, E> {
    fn drop(&mut self) {
        if self.armed {
            self.controller.cancel();
        }
    }
}

impl<E: SyncPlanExecutor> Drop for SyncController<E> {
    fn drop(&mut self) {
        // Drop cannot join. The retained execution task still owns its bounded
        // workers and journals and drains them; retain this controller and call
        // close() to observe that completion and its errors.
        if self.run.get_mut().worker.is_some() {
            self.cancel();
        }
    }
}

impl<E: SyncPlanExecutor> SyncController<E> {
    pub fn new(executor: E, max_in_flight: NonZeroUsize) -> Self {
        Self {
            executor: Arc::new(executor),
            max_in_flight,
            cancelled: Arc::new(AtomicBool::new(false)),
            run: tokio::sync::Mutex::new(ControllerRun::default()),
        }
    }

    pub async fn execute(&self, plan: SyncPlan) -> Result<SyncSummary> {
        let mut run = self.run.lock().await;
        if run.started {
            return Err(ControllerError::AlreadyStarted);
        }
        run.started = true;
        let mut cancellation = ExecutionCancellation {
            controller: self,
            armed: true,
        };
        let execution = ControllerExecution {
            executor: Arc::clone(&self.executor),
            max_in_flight: self.max_in_flight,
            cancelled: Arc::clone(&self.cancelled),
        };
        // The whole async phase is retained, not just leaf workers. Cancelling
        // its waiter cannot drop a directory/group/finalize/removal future while
        // that future owns a queued blocking operation or required cleanup.
        run.worker = Some(tokio::spawn(async move {
            let operation = execution.execute_inner(plan).await;
            if operation.is_err() {
                // Inline-phase failures need the same session cutoff as worker
                // failures, before draining retained native/journal work.
                execution.executor.cancel_mutations();
            } else {
                execution.executor.close_mutation_admission();
            }
            let drain = execution
                .executor
                .close_source_removals()
                .await
                .map_err(|error| ControllerError::backend("source-removal drain", error));
            match drain {
                Ok(removed_sources) => {
                    if execution.cancelled.load(Ordering::Acquire) {
                        let cancelled = ControllerError::Cancelled { removed_sources };
                        match operation {
                            Err(ControllerError::Cancelled { .. }) => Err(cancelled),
                            other => combine_owned_result(Err(cancelled), other.map(|_| ())),
                        }
                    } else {
                        operation.map(|mut summary| {
                            summary.removed_sources = removed_sources;
                            summary
                        })
                    }
                }
                Err(drain) => {
                    execution.executor.cancel_mutations();
                    combine_owned_result(operation, Err(drain))
                }
            }
        }));
        let result = join_execution(&mut run).await;
        cancellation.armed = false;
        result
    }

    /// Real entrypoints retain the controller across an interrupt, close
    /// admission immediately, then await the original execution owner.
    pub async fn execute_until(
        &self,
        plan: SyncPlan,
        stop: impl Future<Output = std::io::Result<()>> + Send,
    ) -> Result<SyncSummary> {
        let interrupted = {
            let execution = self.execute(plan);
            tokio::pin!(execution);
            tokio::select! {
                biased;
                stopped = stop => stopped,
                result = &mut execution => return result,
            }
        };
        self.cancel();
        let drain = self.close().await;
        match (interrupted, drain) {
            (Ok(()), Ok(summary)) => Err(ControllerError::Cancelled {
                removed_sources: summary.map_or(0, |summary| summary.removed_sources),
            }),
            (Ok(()), Err(error @ ControllerError::Cancelled { .. })) => Err(error),
            // A completed failure already retains its authenticated partial
            // outcome. Do not attach a fictitious zero-count cancellation.
            (Ok(()), Err(source)) => Err(source),
            (Err(source), Ok(summary)) => Err(ControllerError::InterruptListener {
                removed_sources: summary.map_or(0, |summary| summary.removed_sources),
                source,
            }),
            (Err(source), Err(ControllerError::Cancelled { removed_sources })) => {
                Err(ControllerError::InterruptListener {
                    removed_sources,
                    source,
                })
            }
            (Err(error), Err(drain)) => combine_owned_result(
                Err(ControllerError::backend("interrupt listener", error)),
                Err(drain),
            ),
        }
    }

    /// Nonblocking cutoff. Admitted native work may finish; there is no rollback.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.executor.cancel_mutations();
    }

    /// Retain this owner after dropping execution and await it here. This also
    /// joins a retained close() waiter if the first close future was cancelled.
    /// Return the joined success summary, or its typed cancellation/failure;
    /// None means no execution is outstanding (never started or already joined).
    pub async fn close(&self) -> Result<Option<SyncSummary>> {
        self.cancel();
        let mut run = self.run.lock().await;
        if run.worker.is_some() {
            join_execution(&mut run).await.map(Some)
        } else {
            Ok(None)
        }
    }
}

async fn join_execution(run: &mut ControllerRun) -> Result<SyncSummary> {
    let result = run
        .worker
        .as_mut()
        .ok_or(ControllerError::AlreadyStarted)?
        .await;
    run.worker.take();
    result.map_err(|error| ControllerError::Worker(error.to_string()))?
}

fn combine_owned_result<T>(operation: Result<T>, drain: Result<()>) -> Result<T> {
    match (operation, drain) {
        (operation, Ok(())) => operation,
        (Ok(_), Err(drain)) => Err(drain),
        (Err(operation), Err(source)) => Err(ControllerError::OwnedDrain {
            operation: Box::new(operation),
            source: Box::new(source),
        }),
    }
}

struct ControllerExecution<E: SyncPlanExecutor> {
    executor: Arc<E>,
    max_in_flight: NonZeroUsize,
    cancelled: Arc<AtomicBool>,
}

impl<E: SyncPlanExecutor> ControllerExecution<E> {
    fn check_active(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(ControllerError::Cancelled { removed_sources: 0 })
        } else {
            Ok(())
        }
    }

    async fn execute_inner(&self, plan: SyncPlan) -> Result<SyncSummary> {
        self.check_active()?;
        let SyncPlan {
            mut reader,
            mut hardlinks,
            mut finalize,
            semantic_summary,
            has_directory_operations,
            first_create,
            operations,
            delete,
            execution_policy,
        } = plan;
        hardlinks.revalidate(&reader).await?;
        let delete_candidates = delete.as_ref().map_or(0, DeletePlan::delete_candidates);
        let mut summary = SyncSummary {
            planned_operations: operations,
            delete_candidates,
            ..semantic_summary
        };
        let runtime_finalize = if has_directory_operations {
            let runtime = self
                .prepare_directories(&mut reader, &mut finalize, execution_policy, &mut summary)
                .await?;
            reader.rewind()?;
            runtime
        } else {
            // A flat plan needs at most root acquisition before file work.
            // Use the first create recorded by preflight rather than replaying
            // every file decision to find it.
            if let Some(path) = first_create {
                self.check_active()?;
                self.executor
                    .prepare_destination_for_create(&path)
                    .await
                    .map_err(|error| ControllerError::backend("destination acquisition", error))?;
            }
            finalize
        };
        let mut workers = JoinSet::<std::result::Result<WorkResult, E::Error>>::new();
        let completed_groups = crate::engine::hardlink_runtime::CompletedGroups::default();
        let mut pool: Option<DirectoryPool<E>> = None;
        let mut batch = Vec::<WorkItem<E::Action>>::new();

        let main_result: Result<()> = async {
            while let Some(record) = reader.next_record().await? {
                self.check_active()?;
                let operation = record.operation;
                if operation.source().is_directory() {
                    dispatch_batch(
                        &self.executor,
                        self.max_in_flight.get(),
                        &mut workers,
                        &mut pool,
                        &mut batch,
                        &mut summary,
                    )
                    .await?;
                    continue;
                }
                if self.executor.supports_whole_hardlink_groups()
                    && operation.source().is_file()
                    && !matches!(operation, SyncOp::Skip { .. })
                {
                    if let Some(key) = operation.source().hardlink_group {
                        let HardlinkPreflight::Ready(catalogue) = &hardlinks else {
                            return Err(crate::engine::hardlink_runtime::GroupError::Invalid(
                                "group execution requires sealed membership",
                            )
                            .into());
                        };
                        let key = *key.as_bytes();
                        let mut group = crate::engine::hardlink_runtime::HardlinkGroupPlan::new(
                            catalogue, &reader, key,
                        )
                        .await?;
                        let first = group.members().await?.first_position().await?;
                        if completed_groups.contains(key, first).await? {
                            continue;
                        }
                        if first != record.position {
                            return Err(crate::engine::hardlink_runtime::GroupError::Invalid(
                                "later member encountered before exact group completion",
                            )
                            .into());
                        }
                        dispatch_batch(
                            &self.executor,
                            self.max_in_flight.get(),
                            &mut workers,
                            &mut pool,
                            &mut batch,
                            &mut summary,
                        )
                        .await?;
                        // One live group owns its inode. Drain ordinary work so
                        // group admission cannot nest behind occupied budgets.
                        while !workers.is_empty() {
                            collect_one::<E>(&mut workers, &mut summary).await?;
                        }
                        self.executor
                            .execute_hardlink_group(&mut group, execution_policy)
                            .await
                            .map_err(|error| ControllerError::backend("hardlink group", error))?
                            .ok_or(crate::engine::hardlink_runtime::GroupError::Invalid(
                                "backend did not execute selected group",
                            ))?;
                        let (work, seal) = group.finish().await?;
                        completed_groups.insert(key, first, seal).await?;
                        summary.main_operations = checked_add(
                            summary.main_operations,
                            work.main_operations,
                            "group operation",
                        )?;
                        summary.files_updated = checked_add(
                            summary.files_updated,
                            work.files_updated,
                            "topology repair",
                        )?;
                        summary.files_skipped = summary
                            .files_skipped
                            .checked_sub(work.files_skipped)
                            .ok_or(ControllerError::CounterOverflow("topology repair skipped"))?;
                        summary.files_transferred = checked_add(
                            summary.files_transferred,
                            work.files_transferred,
                            "group transfer",
                        )?;
                        summary.delta_files =
                            checked_add(summary.delta_files, work.delta_files, "group delta")?;
                        summary.literal_bytes = checked_add(
                            summary.literal_bytes,
                            work.literal_bytes,
                            "group literal-byte",
                        )?;
                        summary.reused_bytes = checked_add(
                            summary.reused_bytes,
                            work.reused_bytes,
                            "group reused-byte",
                        )?;
                        continue;
                    }
                }
                let unchanged = matches!(operation, SyncOp::Unchanged { .. });
                let removal_candidate = match &operation {
                    SyncOp::Unchanged {
                        source,
                        destination,
                        comparison: crate::engine::domain::ContentComparison::Blake3,
                    } if source.is_file() => Some((source.clone(), destination.clone())),
                    _ => None,
                };
                let operation_path = operation.path().clone();
                let lowered = self
                    .executor
                    .lower(operation, execution_policy)
                    .map_err(|error| ControllerError::backend("execution", error))?;
                let Some(main) = lowered else {
                    dispatch_batch(
                        &self.executor,
                        self.max_in_flight.get(),
                        &mut workers,
                        &mut pool,
                        &mut batch,
                        &mut summary,
                    )
                    .await?;
                    if let Some((source, destination)) = removal_candidate {
                        self.executor
                            .remove_unchanged_source(&source, &destination, execution_policy)
                            .await
                            .map_err(|error| ControllerError::backend("execution", error))?;
                    }
                    continue;
                };
                summary.main_operations =
                    checked_add(summary.main_operations, 1, "main operation")?;
                if self.executor.is_directory_action(main.action()) {
                    return Err(ControllerError::InvalidDirectoryReceipt(operation_path));
                }

                let key = self.executor.directory_batch_key(main.action());
                if !batch.is_empty()
                    && (key.is_none()
                        || key
                            != batch
                                .first()
                                .and_then(|item| self.executor.directory_batch_key(item.action())))
                {
                    dispatch_batch(
                        &self.executor,
                        self.max_in_flight.get(),
                        &mut workers,
                        &mut pool,
                        &mut batch,
                        &mut summary,
                    )
                    .await?;
                }
                if key.is_some() {
                    batch.push(main);
                    if batch.len() == 64 {
                        dispatch_batch(
                            &self.executor,
                            self.max_in_flight.get(),
                            &mut workers,
                            &mut pool,
                            &mut batch,
                            &mut summary,
                        )
                        .await?;
                    }
                    continue;
                }
                // Keep unchanged-entry preservation/receipt work ordered.
                if unchanged {
                    let result = self
                        .executor
                        .execute(main)
                        .await
                        .map_err(|error| ControllerError::backend("execution", error))?;
                    record_work_result(&mut summary, result)?;
                    continue;
                }
                while workers.len() >= self.max_in_flight.get() {
                    collect_one::<E>(&mut workers, &mut summary).await?;
                }
                let executor = Arc::clone(&self.executor);
                workers.spawn(async move { executor.execute(main).await });
            }

            dispatch_batch(
                &self.executor,
                self.max_in_flight.get(),
                &mut workers,
                &mut pool,
                &mut batch,
                &mut summary,
            )
            .await?;
            while !workers.is_empty() {
                collect_one::<E>(&mut workers, &mut summary).await?;
            }

            Ok(())
        }
        .await;
        if let Err(error) = main_result {
            self.executor.cancel_mutations();
            // Close endpoint/session admission before joining queued workers.
            // Do not set the cancellation flag or replace the original failure.
            // Stop admitting work, but do not cancel an admitted transaction:
            // it may be crossing its publication point or awaiting blocking
            // filesystem work. Finish every worker before releasing session
            // ownership; failed main work never authorizes delete/finalize.
            let error = join_failed_workers(&mut workers, error).await;
            let joined = if let Some(pool) = pool.take() {
                pool.join().await
            } else {
                Ok(())
            };
            let result = combine_owned_result(Err(error), joined);
            return combine_owned_result(result, self.drain_staging().await);
        }

        if let Some(pool) = pool.take() {
            // All file publications have drained. Closing the pool queue stops
            // its admission before joining; run admission still owns later
            // delete/finalize work. Failure/cancellation closes both earlier.
            if let Err(error) = pool.join().await {
                return combine_owned_result(Err(error), self.drain_staging().await);
            }
        }
        let mut finalize = runtime_finalize;

        let deletion_result = async {
            if let Some(delete) = delete {
                let mut replay = delete.into_replay();
                while let Some(action) = replay.next_action().await? {
                    self.check_active()?;
                    let outcome = self
                        .executor
                        .execute_delete(action)
                        .await
                        .map_err(|error| ControllerError::backend("execution", error))?;
                    if outcome == RemovalOutcome::Removed {
                        summary.deleted_entries =
                            checked_add(summary.deleted_entries, 1, "deleted entry")?;
                    }
                }
            }
            Ok(())
        }
        .await;
        combine_owned_result(deletion_result, self.drain_staging().await)?;

        self.finalize_directories(&mut finalize, &mut summary)
            .await?;

        self.check_active()?;
        self.executor
            .finish_deferred_source_removals()
            .await
            .map_err(|error| ControllerError::backend("execution", error))?;
        self.check_active()?;

        Ok(summary)
    }

    async fn finalize_directories(
        &self,
        finalize: &mut FinalizeJournalReader,
        summary: &mut SyncSummary,
    ) -> Result<()> {
        let mut workers = tokio::task::JoinSet::new();
        let mut paths = Vec::<RelativePath>::new();
        let result = async {
            while let Some(metadata) = finalize.next().await? {
                self.check_active()?;
                // The journal is postorder. Siblings may overlap in time; a
                // parent's setters must wait for every admitted descendant.
                if paths
                    .iter()
                    .any(|path| path.as_path().starts_with(metadata.path.as_path()))
                {
                    while !workers.is_empty() {
                        collect_finalization(&mut workers, &mut paths, summary).await?;
                    }
                }
                while workers.len() >= self.max_in_flight.get() {
                    collect_finalization(&mut workers, &mut paths, summary).await?;
                }
                self.check_active()?;
                paths.push(metadata.path.clone());
                let executor = Arc::clone(&self.executor);
                workers.spawn(async move {
                    let path = metadata.path.clone();
                    (path, executor.execute_finalize(metadata).await)
                });
            }
            while !workers.is_empty() {
                collect_finalization(&mut workers, &mut paths, summary).await?;
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            self.executor.cancel_mutations();
        }
        // Never abort a worker: it may own non-abortable native metadata work.
        let mut result = result;
        while !workers.is_empty() {
            result = combine_owned_result(
                result,
                collect_finalization(&mut workers, &mut paths, summary).await,
            );
        }
        result
    }

    async fn drain_staging(&self) -> Result<()> {
        self.executor
            .drain_staging()
            .await
            .map_err(|error| ControllerError::backend("staging cleanup", error))
    }

    async fn prepare_directories(
        &self,
        reader: &mut PlanJournalReader,
        finalize: &mut FinalizeJournalReader,
        policy: ExecutionPolicy,
        summary: &mut SyncSummary,
    ) -> Result<FinalizeJournalReader> {
        let mut runtime_finalize = FinalizeJournal::new().await?;
        let mut next_directory = finalize.next_forward().await?;
        let mut destination_prepared = false;
        while let Some(operation) = reader.next().await? {
            self.check_active()?;
            if !destination_prepared && matches!(operation, SyncOp::Create { .. }) {
                self.executor
                    .prepare_destination_for_create(operation.path())
                    .await
                    .map_err(|error| ControllerError::backend("destination acquisition", error))?;
                destination_prepared = true;
            }
            let directory = if next_directory
                .as_ref()
                .is_some_and(|record| &record.path == operation.path())
            {
                let record = next_directory.take();
                next_directory = finalize.next_forward().await?;
                record
            } else {
                None
            };
            if let Some(record) = &directory {
                if matches!(record.target, DirectoryTarget::Observed(_)) {
                    runtime_finalize.append(record).await?;
                }
            }
            if !operation.source().is_directory() {
                if directory.is_some() {
                    return Err(ControllerError::InvalidDirectoryReceipt(
                        operation.path().clone(),
                    ));
                }
                continue;
            }
            let path = operation.path().clone();
            let main = self
                .executor
                .lower(operation, policy)
                .map_err(|error| ControllerError::backend("directory preparation", error))?;
            let Some(main) = main else {
                if directory.is_some_and(|record| record.target == DirectoryTarget::Create) {
                    return Err(ControllerError::InvalidDirectoryReceipt(path));
                }
                continue;
            };
            if !self.executor.is_directory_action(main.action()) {
                return Err(ControllerError::InvalidDirectoryReceipt(path));
            }
            summary.main_operations = checked_add(summary.main_operations, 1, "main operation")?;
            let result = self
                .executor
                .execute(main)
                .await
                .map_err(|error| ControllerError::backend("directory preparation", error))?;
            let Some(mut record) = directory else {
                return Err(ControllerError::InvalidDirectoryReceipt(path));
            };
            let WorkResult::DirectoryPrepared(identity) = result else {
                return Err(ControllerError::InvalidDirectoryReceipt(record.path));
            };
            if record.target != DirectoryTarget::Create {
                return Err(ControllerError::InvalidDirectoryReceipt(record.path));
            }
            record.target = DirectoryTarget::Observed(identity);
            runtime_finalize.append(&record).await?;
        }
        if let Some(record) = next_directory {
            return Err(ControllerError::InvalidDirectoryReceipt(record.path));
        }
        Ok(runtime_finalize.seal().await?)
    }
}

fn directory_finalize_metadata(
    source: &Entry,
    destination: Option<&Entry>,
    destination_path: &RelativePath,
    policy: ComparisonPolicy,
) -> Result<Option<FinalizeMetadata>> {
    if !source.is_directory() || destination.is_some_and(|entry| !entry.is_directory()) {
        return Ok(None);
    }

    let final_entry = match destination {
        Some(destination)
            if policy.ignore_existing
                || (policy.update_only && destination.modified > source.modified) =>
        {
            destination
        }
        _ => source,
    };
    let preserve_source = !destination.is_some_and(|entry| {
        policy.ignore_existing || (policy.update_only && entry.modified > source.modified)
    });
    let unix_mode = if policy.preserve_permissions {
        let observed = final_entry
            .unix_mode
            .ok_or_else(|| ControllerError::MissingPreservedMode(source.path.clone()))?;
        Some(if preserve_source {
            crate::endpoint::transfer::ModeIntent::Source
        } else {
            crate::endpoint::transfer::ModeIntent::Exact(observed)
        })
    } else {
        None
    };
    let modified = policy.preserve_times.then_some(if preserve_source {
        crate::engine::finalize_journal::TimeIntent::Source
    } else {
        crate::engine::finalize_journal::TimeIntent::Exact(final_entry.modified)
    });
    if !preserve_source && unix_mode.is_none() && modified.is_none() {
        return Ok(None);
    }
    Ok(Some(FinalizeMetadata {
        path: destination_path.clone(),
        source_path: source.path.clone(),
        source_identity: source
            .identity
            .ok_or_else(|| ControllerError::MissingDirectoryIdentity(source.path.clone()))?,
        target: match destination {
            None => DirectoryTarget::Create,
            Some(entry) => DirectoryTarget::Observed(
                entry
                    .identity
                    .ok_or_else(|| ControllerError::MissingDirectoryIdentity(entry.path.clone()))?,
            ),
        },
        preserve_source,
        unix_mode,
        modified,
    }))
}
async fn collect_finalization<E: std::error::Error + Send + Sync + 'static>(
    workers: &mut tokio::task::JoinSet<(RelativePath, std::result::Result<(), E>)>,
    paths: &mut Vec<RelativePath>,
    summary: &mut SyncSummary,
) -> Result<()> {
    let (path, result) = workers
        .join_next()
        .await
        .ok_or_else(|| ControllerError::Worker("missing directory finalization worker".into()))?
        .map_err(|error| ControllerError::Worker(error.to_string()))?;
    paths.retain(|active| *active != path);
    result.map_err(|error| ControllerError::CommittedDirectoryFinalization {
        path,
        source: Box::new(error),
    })?;
    summary.finalized_metadata = checked_add(summary.finalized_metadata, 1, "finalized metadata")?;
    Ok(())
}

async fn join_failed_workers<E: std::error::Error + Send + Sync + 'static>(
    workers: &mut JoinSet<std::result::Result<WorkResult, E>>,
    mut error: ControllerError,
) -> ControllerError {
    let mut transfers = 0;
    while let Some(result) = workers.join_next().await {
        match result {
            Ok(Ok(WorkResult::Transfer(_))) => transfers += 1,
            Ok(Ok(WorkResult::Metadata | WorkResult::DirectoryPrepared(_))) => {}
            Ok(Err(secondary)) => {
                error = ControllerError::JoinedOperations {
                    operation: Box::new(error),
                    sibling: Box::new(ControllerError::backend("execution", secondary)),
                };
            }
            Err(secondary) => {
                error = ControllerError::OwnedDrain {
                    operation: Box::new(error),
                    source: Box::new(secondary),
                };
            }
        }
    }
    if transfers == 0 {
        error
    } else {
        ControllerError::CompletedDuringDrain {
            operation: Box::new(error),
            transfers,
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn failure_drain_reports_confirmed_transfers_without_masking_errors() {
    let mut workers = JoinSet::<std::result::Result<WorkResult, std::io::Error>>::new();
    workers.spawn(async {
        Ok(WorkResult::Transfer(TransferSummary {
            file_size: 1,
            digest: [0; 32],
            literal_bytes: 1,
            reused_bytes: 0,
        }))
    });
    workers.spawn(async { Err(std::io::Error::other("sibling failed")) });
    workers.spawn(async { Ok(WorkResult::Metadata) });
    let error =
        join_failed_workers(&mut workers, ControllerError::Worker("first failed".into())).await;
    assert!(workers.is_empty());
    let ControllerError::CompletedDuringDrain {
        operation,
        transfers: 1,
    } = &error
    else {
        panic!("expected one confirmed transfer: {error:?}");
    };
    assert!(matches!(
        operation.as_ref(),
        ControllerError::JoinedOperations { .. }
    ));
    let message = error.to_string();
    assert!(message.contains("first failed"));
    assert!(message.contains("sibling failed"));
    assert!(message.contains("1 additional transfer"));
}

async fn collect_one<E: SyncPlanExecutor>(
    workers: &mut JoinSet<std::result::Result<WorkResult, E::Error>>,
    summary: &mut SyncSummary,
) -> Result<()> {
    let result = workers
        .join_next()
        .await
        .ok_or_else(|| ControllerError::Worker("worker set ended early".to_string()))?
        .map_err(|error| ControllerError::Worker(error.to_string()))?;
    match result {
        Ok(result) => record_work_result(summary, result),
        Err(error) => Err(ControllerError::backend("execution", error)),
    }
}

pub(crate) fn record_work_result(summary: &mut SyncSummary, result: WorkResult) -> Result<()> {
    match result {
        WorkResult::Transfer(transfer) => record_transfer(summary, transfer),
        WorkResult::Metadata => Ok(()),
        WorkResult::DirectoryPrepared(_) => Err(ControllerError::Worker(
            "directory executed as leaf work".into(),
        )),
    }
}

fn record_transfer(summary: &mut SyncSummary, transfer: TransferSummary) -> Result<()> {
    summary.files_transferred = checked_add(summary.files_transferred, 1, "file transfer")?;
    if transfer.reused_bytes > 0 {
        summary.delta_files = checked_add(summary.delta_files, 1, "delta file")?;
    }
    summary.literal_bytes = checked_add(
        summary.literal_bytes,
        transfer.literal_bytes,
        "literal-byte",
    )?;
    summary.reused_bytes = checked_add(summary.reused_bytes, transfer.reused_bytes, "reused-byte")?;
    Ok(())
}

fn record_preview_operation(preview: &mut SyncPreview, operation: &SyncOp) -> Result<()> {
    match operation {
        SyncOp::Create { source, .. } => match source.kind {
            EntryKind::File => {
                preview.files_created =
                    checked_add(preview.files_created, 1, "preview created file")?;
                preview.bytes_to_create =
                    checked_add(preview.bytes_to_create, source.size, "preview create byte")?;
            }
            EntryKind::Directory => {
                preview.dirs_created =
                    checked_add(preview.dirs_created, 1, "preview created directory")?;
            }
            EntryKind::Symlink => {
                preview.symlinks_created =
                    checked_add(preview.symlinks_created, 1, "preview created symlink")?;
            }
        },
        SyncOp::Update { source, .. } | SyncOp::Replace { source, .. } => match source.kind {
            EntryKind::File => {
                preview.files_updated =
                    checked_add(preview.files_updated, 1, "preview updated file")?;
                preview.bytes_to_update =
                    checked_add(preview.bytes_to_update, source.size, "preview update byte")?;
            }
            EntryKind::Directory => {}
            EntryKind::Symlink => {
                preview.symlinks_created =
                    checked_add(preview.symlinks_created, 1, "preview replaced symlink")?;
            }
        },
        SyncOp::Metadata { source, .. } => {
            if !matches!(source.kind, EntryKind::Directory) {
                preview.files_updated =
                    checked_add(preview.files_updated, 1, "preview metadata update")?;
            }
        }
        SyncOp::Skip { .. } | SyncOp::Unchanged { .. } => {
            preview.files_skipped = checked_add(preview.files_skipped, 1, "preview skipped entry")?;
        }
    }
    Ok(())
}

fn record_semantic_operation(summary: &mut SyncSummary, operation: &SyncOp) -> Result<()> {
    match operation {
        SyncOp::Create { source, .. } => match source.kind {
            EntryKind::File => {
                summary.files_created = checked_add(summary.files_created, 1, "created file")?;
            }
            EntryKind::Directory => {
                summary.dirs_created = checked_add(summary.dirs_created, 1, "created directory")?;
            }
            EntryKind::Symlink => {
                summary.symlinks_created =
                    checked_add(summary.symlinks_created, 1, "created symlink")?;
            }
        },
        SyncOp::Update { source, .. } | SyncOp::Replace { source, .. } => match source.kind {
            EntryKind::File => {
                summary.files_updated = checked_add(summary.files_updated, 1, "updated file")?;
            }
            EntryKind::Directory => {}
            EntryKind::Symlink => {
                summary.symlinks_created =
                    checked_add(summary.symlinks_created, 1, "replaced symlink")?;
            }
        },
        SyncOp::Metadata { source, .. } => {
            if !matches!(source.kind, EntryKind::Directory) {
                summary.files_updated = checked_add(summary.files_updated, 1, "metadata update")?;
            }
        }
        SyncOp::Skip { .. } | SyncOp::Unchanged { .. } => {
            summary.files_skipped = checked_add(summary.files_skipped, 1, "skipped entry")?;
        }
    }
    Ok(())
}

fn checked_add(value: u64, increment: u64, counter: &'static str) -> Result<u64> {
    value
        .checked_add(increment)
        .ok_or(ControllerError::CounterOverflow(counter))
}

#[cfg(test)]
#[path = "controller/namespace_tests.rs"]
mod namespace_tests;

#[cfg(test)]
const TEST_NAMESPACE: crate::engine::namespace::FixedNamespaceQualification =
    crate::engine::namespace::FixedNamespaceQualification(
        crate::engine::namespace::NamespaceSemantics::UNSPECIFIED,
    );

#[cfg(all(test, unix))]
#[path = "controller/lifecycle_tests.rs"]
mod lifecycle_tests;

#[cfg(all(test, unix))]
#[path = "controller/removal_lifecycle_tests.rs"]
mod removal_lifecycle_tests;

#[cfg(test)]
mod tests {
    use crate::engine::executor::SyncExecutor;

    use super::*;
    use crate::engine::delete_plan::DeleteLimit;
    use crate::engine::domain::{Entry, EntryKind, SyncOp, Timestamp};
    use crate::engine::namespace::{
        FixedNamespaceQualification, NamespacePreflightError, NamespaceSemantics,
    };
    use crate::engine::reconcile::BoxError;
    use futures::{stream, StreamExt};
    use std::path::PathBuf;

    fn path(value: &str) -> RelativePath {
        RelativePath::new(PathBuf::from(value)).unwrap()
    }

    fn file(value: &str, size: u64, modified: i64) -> Entry {
        let mut entry = Entry::file(path(value), size, Timestamp::new(modified, 0).unwrap());
        entry.unix_mode = Some(0o644);
        entry
    }

    fn directory(value: &str, mode: u32) -> Entry {
        let mut entry = Entry::directory(path(value), Timestamp::UNIX_EPOCH);
        entry.unix_mode = Some(mode);
        entry.identity = Some(crate::engine::domain::EntryIdentity::from_bytes([7; 32]));
        entry
    }

    fn entries(values: Vec<Entry>) -> EntryStream {
        EntryStream::new(stream::iter(values.into_iter().map(Ok::<Entry, BoxError>)))
    }

    #[tokio::test]
    async fn preflight_finishes_both_discovery_streams_before_comparison() {
        let source_done = Arc::new(AtomicBool::new(false));
        let destination_done = Arc::new(AtomicBool::new(false));
        let discovery = |entry, done: Arc<AtomicBool>| {
            EntryStream::new(
                stream::iter([Ok::<_, BoxError>(entry)]).chain(stream::poll_fn(move |_| {
                    done.store(true, Ordering::SeqCst);
                    std::task::Poll::Ready(None)
                })),
            )
        };
        let reconciler = OrderedReconciler::new(
            discovery(file("a", 8, 1), source_done.clone()),
            discovery(file("a", 8, 2), destination_done.clone()),
        )
        .with_local_metadata_streaming(true);
        preflight_sync_scoped_with_content(
            reconciler,
            ComparisonPolicy {
                mode: crate::engine::planner::ComparisonMode::Checksum,
                ..ComparisonPolicy::default()
            },
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
            |_| futures::future::ready(Ok(false)),
            move |_, _| {
                assert!(source_done.load(Ordering::SeqCst));
                assert!(destination_done.load(Ordering::SeqCst));
                futures::future::ready(Ok(true))
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn local_metadata_planning_merges_early_but_requires_terminal_discovery() {
        let compared = std::cell::Cell::new(false);
        let ended = std::sync::Arc::new(AtomicBool::new(false));
        let end = Arc::clone(&ended);
        let source = EntryStream::new(stream::iter([Ok(file("a", 8, 1))]).chain(stream::once(
            async move {
                end.store(true, Ordering::SeqCst);
                Err(Box::new(std::io::Error::other("late discovery failure")) as BoxError)
            },
        )));
        let result = preflight_sync_scoped_with_content(
            OrderedReconciler::new(source, entries(vec![file("a", 8, 2)]))
                .with_local_metadata_streaming(true),
            ComparisonPolicy::default(),
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| {
                assert!(!ended.load(Ordering::SeqCst));
                compared.set(true);
                true
            },
            |_| futures::future::ready(Ok(false)),
            |_, _| async { panic!("metadata planning must not request content") },
        )
        .await;
        assert!(result.is_err());
        assert!(compared.get());
        assert!(ended.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn preflight_discovery_failure_prevents_comparison_requests() {
        let compared = Arc::new(AtomicBool::new(false));
        let observed = compared.clone();
        let source = EntryStream::new(stream::iter([
            Ok(file("a", 8, 1)),
            Err(Box::new(std::io::Error::other("late discovery failure")) as BoxError),
        ]));
        let result = preflight_sync_scoped_with_content(
            OrderedReconciler::new(source, entries(vec![file("a", 8, 2)])),
            ComparisonPolicy {
                mode: crate::engine::planner::ComparisonMode::Checksum,
                ..ComparisonPolicy::default()
            },
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
            |_| futures::future::ready(Ok(false)),
            move |_, _| {
                observed.store(true, Ordering::SeqCst);
                futures::future::ready(Ok(true))
            },
        )
        .await;
        assert!(result.is_err());
        assert!(!compared.load(Ordering::SeqCst));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn native_source_race_joins_cutoff_sibling_before_fresh_retry() {
        use crate::endpoint::source_root::SourceRoot;
        use crate::endpoint::transfer::{
            transfer_file, transfer_file_with_hook, SourceExpectation, TransferIdentity,
            TransferOptions,
        };
        use crate::engine::executor::ExecutionError;
        use crate::error::SyncError;
        use crate::rooted_fs::RootedFsError;
        use futures::TryStreamExt;
        use std::os::unix::fs::MetadataExt;

        let source_dir = tempfile::tempdir().unwrap();
        let destination_dir = tempfile::tempdir().unwrap();
        for name in ["a", "b"] {
            std::fs::write(source_dir.path().join(name), b"SOURCE").unwrap();
            std::fs::write(destination_dir.path().join(name), b"OLD").unwrap();
        }
        let source = SourceRoot::open(source_dir.path().to_path_buf())
            .await
            .unwrap();
        let original = source
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let (destination, namespace) =
            crate::endpoint::local::LocalEndpoint::new(destination_dir.path().to_path_buf())
                .with_namespace_qualification()
                .await
                .unwrap();
        namespace.seal().await.unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (release, held) = std::sync::mpsc::channel();
        let held = Arc::new(std::sync::Mutex::new(held));
        let mut workers = JoinSet::new();
        for entry in &original {
            let entry = entry.clone();
            let endpoint = source.endpoint();
            let destination = destination.clone();
            let barrier = barrier.clone();
            let held = held.clone();
            let source_path = source_dir.path().join("a");
            let old = std::fs::symlink_metadata(destination_dir.path().join(entry.path.as_path()))
                .unwrap();
            let old =
                crate::endpoint::local_identity::metadata_identity(&old, EntryKind::File).unwrap();
            workers.spawn(async move {
                let name = entry.path.as_path().to_path_buf();
                let origin = name == std::path::Path::new("a");
                transfer_file_with_hook(
                    &endpoint,
                    &name,
                    &destination,
                    &name,
                    TransferOptions {
                        update: true,
                        verify: true,
                        follow_symlinks: false,
                        rate_limiter: None,
                        preservation: Default::default(),
                        preservation_request: Default::default(),
                        preserve_flags: false,
                        metadata: crate::endpoint::transfer::MetadataIntent {
                            preserve_times: true,
                            ..Default::default()
                        },
                        identity: TransferIdentity {
                            source: SourceExpectation::Scanned(entry.identity.unwrap()),
                            destination: crate::endpoint::ExpectedDestination::Unchanged(old),
                        },
                    },
                    Arc::new(move || {
                        // Both real COPY workers own populated private staging.
                        barrier.wait();
                        if origin {
                            std::fs::write(&source_path, b"changed SOURCE").unwrap();
                        } else {
                            held.lock().unwrap().recv().unwrap();
                        }
                    }),
                )
                .await
                .map(|_| WorkResult::Metadata)
                .map_err(ExecutionError::Endpoint)
            });
        }
        let first = collect_one::<crate::engine::executor::SyncExecutor>(
            &mut workers,
            &mut SyncSummary::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&first, ControllerError::Backend { source, .. }
            if matches!(source.downcast_ref::<ExecutionError>(),
                Some(ExecutionError::Endpoint(SyncError::SourceChanged { .. })))),
            "{first:?}"
        );
        let snapshot = || {
            ["a", "b"].map(|name| {
                let m = std::fs::symlink_metadata(source_dir.path().join(name)).unwrap();
                (
                    m.dev(),
                    m.ino(),
                    m.mode(),
                    m.nlink(),
                    m.len(),
                    m.mtime(),
                    m.mtime_nsec(),
                    m.ctime(),
                    m.ctime_nsec(),
                )
            })
        };
        let before = snapshot();
        let joined = join_failed_workers(&mut workers, first);
        tokio::pin!(joined);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(
            joined.as_mut().poll(&mut context).is_pending(),
            "retry boundary detached native sibling"
        );
        release.send(()).unwrap();
        let result = joined.await;
        let ControllerError::JoinedOperations { operation, sibling } = result else {
            panic!("expected joined operations: {result:?}")
        };
        assert!(matches!(*operation, ControllerError::Backend { .. }));
        assert!(matches!(*sibling, ControllerError::Backend { source, .. }
            if matches!(source.downcast_ref::<ExecutionError>(),
                Some(ExecutionError::Endpoint(SyncError::Io(io)))
                    if matches!(io.get_ref().and_then(|e| e.downcast_ref::<RootedFsError>()),
                        Some(RootedFsError::SourceRaceCutoff)))));
        assert_eq!(
            std::fs::read_dir(destination_dir.path()).unwrap().count(),
            2,
            "both private aborts must complete"
        );
        for name in ["a", "b"] {
            assert_eq!(
                std::fs::read(destination_dir.path().join(name)).unwrap(),
                b"OLD"
            );
        }
        source.retire_failed_run(true).await.unwrap();
        assert!(matches!(
            source
                .rooted()
                .validate_source_path_blocking(&original[1].path),
            Err(RootedFsError::SourceRaceCutoff)
        ));
        std::fs::write(source_dir.path().join("arrival"), b"fresh child").unwrap();
        let next = source.retry_after_source_change().await.unwrap();
        let fresh = next
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(fresh.len(), 3);
        // A fresh destination run must not retain the old SOURCE-effects proof.
        let (destination, namespace) =
            crate::endpoint::local::LocalEndpoint::new(destination_dir.path().to_path_buf())
                .with_namespace_qualification()
                .await
                .unwrap();
        namespace.seal().await.unwrap();
        for entry in fresh {
            transfer_file(
                &next.endpoint(),
                entry.path.as_path(),
                &destination,
                entry.path.as_path(),
                TransferOptions {
                    update: entry.path.as_path() != std::path::Path::new("arrival"),
                    verify: true,
                    follow_symlinks: false,
                    rate_limiter: None,
                    preservation: Default::default(),
                    preservation_request: Default::default(),
                    preserve_flags: false,
                    metadata: crate::endpoint::transfer::MetadataIntent {
                        preserve_times: true,
                        ..Default::default()
                    },
                    identity: TransferIdentity {
                        source: SourceExpectation::Scanned(entry.identity.unwrap()),
                        destination: if entry.path.as_path() == std::path::Path::new("arrival") {
                            crate::endpoint::ExpectedDestination::Absent
                        } else {
                            let old = std::fs::symlink_metadata(
                                destination_dir.path().join(entry.path.as_path()),
                            )
                            .unwrap();
                            crate::endpoint::ExpectedDestination::Unchanged(
                                crate::endpoint::local_identity::metadata_identity(
                                    &old,
                                    EntryKind::File,
                                )
                                .unwrap(),
                            )
                        },
                    },
                },
            )
            .await
            .unwrap();
            assert_eq!(
                std::fs::read(source_dir.path().join(entry.path.as_path())).unwrap(),
                std::fs::read(destination_dir.path().join(entry.path.as_path())).unwrap()
            );
        }
        assert_eq!(
            snapshot(),
            before,
            "copy/retry must not mutate SOURCE metadata"
        );
        assert!(matches!(
            source
                .rooted()
                .validate_source_path_blocking(&original[1].path),
            Err(RootedFsError::SourceRaceCutoff)
        ));
        assert!(
            source.begin_run().await.is_err(),
            "failed owner cannot be revived"
        );
    }

    #[tokio::test]
    async fn failed_preflight_stops_both_scans_and_waits_for_native_cleanup() {
        let mut scans = Vec::new();
        let mut gates = Vec::new();
        let mut scratch_paths = Vec::new();
        for source in [true, false] {
            let scratch = tempfile::tempdir().unwrap();
            scratch_paths.push(scratch.path().to_path_buf());
            let (closed_tx, closed_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let scan = EntryStream::spawn_blocking(1, move |sender| {
                let _scratch = scratch;
                if source {
                    let _ = sender.blocking_send(Err(Box::new(std::io::Error::other(
                        "injected source failure",
                    ))));
                }
                let entry = Entry::file(
                    RelativePath::new("queued").unwrap(),
                    1,
                    Timestamp::UNIX_EPOCH,
                );
                while sender.blocking_send(Ok(entry.clone())).is_ok() {}
                closed_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            });
            // Source filters must retain, rather than erase, worker ownership.
            scans.push(scan.filter_map(|entry| std::future::ready(Some(entry))));
            gates.push((closed_rx, release_tx));
        }
        let destination = scans.pop().unwrap();
        let source = scans.pop().unwrap();
        let task = tokio::spawn(preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        ));
        let ((source_closed, source_release), (dest_closed, dest_release)) =
            (gates.remove(0), gates.remove(0));
        let queues_closed = tokio::task::spawn_blocking(move || {
            let deadline = std::time::Duration::from_secs(10);
            source_closed.recv_timeout(deadline).is_ok()
                && dest_closed.recv_timeout(deadline).is_ok()
        })
        .await
        .unwrap();
        let returned_early = task.is_finished();
        let scratch_retained = scratch_paths.iter().all(|path| path.exists());
        // Release native work even when testing a broken drain implementation.
        let _ = source_release.send(());
        let _ = dest_release.send(());
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            queues_closed,
            "both queues must close before joining either worker"
        );
        assert!(!returned_early, "preflight detached admitted native work");
        assert!(scratch_retained);
        assert!(matches!(
            outcome,
            Err(ControllerError::Reconcile(EngineError::Endpoint {
                side: crate::engine::reconcile::Side::Source,
                ..
            }))
        ));
        assert!(
            scratch_paths.iter().all(|path| !path.exists()),
            "worker scratch survived preflight return"
        );
    }

    #[test]
    fn failed_or_cancelled_hardlink_membership_cannot_retry_or_reach_execution() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(hardlink_membership_failure_cases());
    }

    async fn hardlink_membership_failure_cases() {
        use crate::engine::domain::EntryIdentity;
        for (cancel, preview) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut a = file("a", 6, 0);
            a.identity = Some(EntryIdentity::from_bytes([1; 32]));
            a.hardlink_group = Some(EntryIdentity::from_bytes([1; 32]));
            let mut b = a.clone();
            b.path = path("b");
            b.identity = Some(EntryIdentity::from_bytes([2; 32]));
            let mut old_a = a.clone();
            old_a.identity = Some(EntryIdentity::from_bytes([9; 32]));
            old_a.hardlink_group = None;
            let mut old_b = old_a.clone();
            old_b.path = path("b");
            old_b.size = 1;
            let mut plan = preflight_sync(
                entries(vec![a, b]),
                entries(vec![old_a, old_b]),
                ComparisonPolicy::default(),
                None,
                crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
                |_| true,
            )
            .await
            .unwrap();
            if cancel {
                // Stall actual journal I/O in this runtime's single blocking
                // slot. Cancellation must poison plan authority before any
                // asynchronous read can complete, not just a hash callback.
                let (entered, receiving) = tokio::sync::oneshot::channel();
                let (release, released) = std::sync::mpsc::channel();
                let worker = tokio::task::spawn_blocking(move || {
                    entered.send(()).unwrap();
                    released.recv().unwrap();
                });
                receiving.await.unwrap();
                let pending = {
                    let sealing = plan.seal_hardlink_membership();
                    tokio::pin!(sealing);
                    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
                    sealing.as_mut().poll(&mut context).is_pending()
                };
                release.send(()).unwrap();
                worker.await.unwrap();
                assert!(pending, "collection completed despite blocked journal I/O");
            } else {
                assert!(matches!(
                    plan.seal_hardlink_membership().await,
                    Err(ControllerError::HardlinkPreflight(
                        crate::engine::hardlink_preflight::HardlinkPreflightError::SourceChanged { .. }
                    ))
                ));
            }
            // Fresh validation must not certify the remaining suffix after
            // cancellation or inconsistent original source observations.
            assert!(plan.seal_hardlink_membership().await.is_err());
            let result = if preview {
                preview_sync(plan, |_| panic!("failed preflight reached preview output"))
                    .await
                    .map(|_| ())
            } else {
                let executor = FailingExecutor {
                    started: Arc::new(tokio::sync::Notify::new()),
                    failed: Arc::new(tokio::sync::Notify::new()),
                    release: Arc::new(tokio::sync::Notify::new()),
                    completed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    tail_mutations: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                };
                SyncController::new(executor, NonZeroUsize::new(1).unwrap())
                    .execute(plan)
                    .await
                    .map(|_| ())
            };
            assert!(matches!(result, Err(ControllerError::HardlinkPreflight(_))));
        }
    }

    struct FailingExecutor {
        started: Arc<tokio::sync::Notify>,
        failed: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        completed: Arc<std::sync::atomic::AtomicBool>,
        tail_mutations: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl SyncPlanExecutor for FailingExecutor {
        type Action = Entry;
        type Error = std::io::Error;

        fn lower(
            &self,
            op: SyncOp,
            _policy: ExecutionPolicy,
        ) -> std::io::Result<Option<WorkItem<Entry>>> {
            match op {
                SyncOp::Create { source, .. } => {
                    Ok(Some(WorkItem::new(source, Default::default())))
                }
                _ => Ok(None),
            }
        }

        fn is_directory_action(&self, action: &Entry) -> bool {
            action.is_directory()
        }

        fn cancel_mutations(&self) {
            self.failed.notify_one();
        }

        async fn execute(&self, item: WorkItem<Entry>) -> std::io::Result<WorkResult> {
            if item.action().path == path("a") {
                self.started.notify_one();
                self.release.notified().await;
                self.completed
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(WorkResult::Transfer(TransferSummary {
                    file_size: 1,
                    digest: [0; 32],
                    literal_bytes: 1,
                    reused_bytes: 0,
                }))
            } else {
                self.started.notified().await;
                Err(std::io::Error::other("injected main-work failure"))
            }
        }

        async fn execute_delete(&self, _action: DeleteAction) -> std::io::Result<RemovalOutcome> {
            self.tail_mutations
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(RemovalOutcome::Removed)
        }

        async fn execute_finalize(&self, _metadata: FinalizeMetadata) -> std::io::Result<()> {
            self.tail_mutations
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        async fn finish_deferred_source_removals(&self) -> std::io::Result<()> {
            Ok(())
        }

        async fn close_source_removals(&self) -> std::io::Result<u64> {
            Ok(0)
        }

        async fn remove_unchanged_source(
            &self,
            _source: &Entry,
            _destination: &Entry,
            _policy: ExecutionPolicy,
        ) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn main_failure_drains_admitted_work_without_delete_or_finalize() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let plan = preflight_sync(
            entries(vec![
                directory("0dir", 0o755),
                file("a", 1, 1),
                file("b", 1, 1),
            ]),
            entries(vec![directory("0dir", 0o755), file("obsolete", 1, 1)]),
            ComparisonPolicy {
                preserve_times: true,
                ..Default::default()
            },
            Some(DeletePolicy {
                limit: DeleteLimit::Percentage(100),
                force: false,
            }),
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await
        .unwrap();
        let failed = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let completed = Arc::new(AtomicBool::new(false));
        let tail_mutations = Arc::new(AtomicUsize::new(0));
        let controller = SyncController::new(
            FailingExecutor {
                started: Arc::new(tokio::sync::Notify::new()),
                failed: Arc::clone(&failed),
                release: Arc::clone(&release),
                completed: Arc::clone(&completed),
                tail_mutations: Arc::clone(&tail_mutations),
            },
            NonZeroUsize::new(2).unwrap(),
        );
        let execution = tokio::spawn(async move { controller.execute(plan).await });
        // The controller has observed the primary error and closed admission;
        // the earlier admitted transfer is still waiting to finish.
        failed.notified().await;
        assert!(
            !execution.is_finished(),
            "session returned while a transaction was still active"
        );
        release.notify_one();
        let error = execution.await.unwrap().unwrap_err();
        assert!(matches!(error, ControllerError::CompletedDuringDrain {
            operation, transfers: 1,
        } if matches!(*operation, ControllerError::Backend { .. })));
        assert!(completed.load(Ordering::SeqCst));
        assert_eq!(tail_mutations.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn preflight_spools_source_backed_operations_in_order() {
        let source = entries(vec![file("a", 1, 1), file("c", 3, 1)]);
        let destination = entries(vec![file("b", 2, 1), file("c", 3, 1)]);
        let mut plan = preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await
        .unwrap();

        assert_eq!(plan.operations(), 2);
        assert!(matches!(
            plan.reader.next().await.unwrap(),
            Some(SyncOp::Create { source, .. }) if source.path == path("a")
        ));
        assert!(matches!(
            plan.reader.next().await.unwrap(),
            Some(SyncOp::Unchanged { source, .. }) if source.path == path("c")
        ));
        assert!(plan.reader.next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn execution_only_plan_counts_unchanged_leaves_without_journaling_them() {
        let source = entries(vec![file("a", 1, 1), file("c", 3, 1)]);
        let destination = entries(vec![file("c", 3, 1)]);
        let mut plan = preflight_with_options(
            OrderedReconciler::with_scope(
                source,
                destination,
                crate::engine::domain::SyncScope::Tree,
            ),
            PlanOptions {
                comparison: ComparisonPolicy::default(),
                delete: None,
                retain_unchanged_leaves: false,
            },
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
            |_| std::future::ready(Ok(true)),
            |_, _| std::future::ready(Ok(false)),
        )
        .await
        .unwrap();
        assert_eq!(plan.operations(), 2);
        assert_eq!(plan.semantic_summary.files_skipped, 1);
        assert!(
            matches!(plan.reader.next().await.unwrap(), Some(SyncOp::Create { source, .. }) if source.path == path("a"))
        );
        assert!(plan.reader.next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn semantic_scope_skips_work_without_hiding_source_from_delete_preflight() {
        let source = entries(vec![file("parent/keep", 1, 1)]);
        let destination = entries(vec![directory("parent", 0o755), file("remove", 1, 1)]);
        let mut plan = preflight_sync_scoped(
            source,
            destination,
            ComparisonPolicy::default(),
            Some(DeletePolicy {
                limit: DeleteLimit::Percentage(100),
                force: false,
            }),
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| false,
            |_| true,
        )
        .await
        .unwrap();

        assert_eq!(plan.operations(), 0);
        assert_eq!(plan.eligible_destination_entries(), 2);
        assert_eq!(plan.delete_candidates(), 1);
        assert!(plan.reader.next().await.unwrap().is_none());

        let mut replay = plan.delete.take().unwrap().into_replay();
        assert_eq!(
            replay.next_action().await.unwrap(),
            Some(crate::engine::delete_plan::DeleteAction {
                path: path("remove"),
                kind: EntryKind::File,
                identity: None,
            })
        );
        assert_eq!(replay.next_action().await.unwrap(), None);
    }

    #[tokio::test]
    async fn existing_only_source_directory_does_not_queue_finalize_metadata() {
        let mut plan = preflight_sync(
            entries(vec![directory("missing", 0o755)]),
            entries(vec![]),
            ComparisonPolicy {
                existing_only: true,
                preserve_times: true,
                ..ComparisonPolicy::default()
            },
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await
        .unwrap();

        assert!(matches!(
            plan.reader.next().await.unwrap(),
            Some(SyncOp::Skip {
                source,
                reason: crate::engine::domain::SkipReason::MissingDestination,
            }) if source.path == path("missing")
        ));
        assert!(plan.reader.next().await.unwrap().is_none());
        assert!(plan.finalize.next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn preview_counts_semantic_work_and_exact_deletes_without_execution() {
        let source = entries(vec![
            file("create", 4, 1),
            file("skip", 1, 1),
            file("update", 5, 2),
        ]);
        let destination = entries(vec![
            file("remove", 3, 1),
            file("skip", 1, 1),
            file("update", 3, 1),
        ]);
        let plan = preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            Some(DeletePolicy {
                limit: DeleteLimit::Percentage(100),
                force: false,
            }),
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await
        .unwrap();

        let preview = preview_sync(plan, |_| {}).await.unwrap();
        assert_eq!(preview.planned_operations, 3);
        assert_eq!(preview.files_created, 1);
        assert_eq!(preview.files_updated, 1);
        assert_eq!(preview.files_skipped, 1);
        assert_eq!(preview.delete_candidates, 1);
        assert_eq!(preview.bytes_to_create, 4);
        assert_eq!(preview.bytes_to_update, 5);
    }

    #[tokio::test]
    async fn checksum_preflight_fails_before_execution() {
        let source = entries(vec![file("a", 4, 1)]);
        let destination = entries(vec![file("a", 4, 2)]);
        let policy = ComparisonPolicy {
            mode: crate::engine::planner::ComparisonMode::Checksum,
            ..ComparisonPolicy::default()
        };

        assert!(matches!(
            preflight_sync(source, destination, policy, None, crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE), |_| true).await,
            Err(ControllerError::UnsupportedContentComparison(value))
                if value == path("a")
        ));
    }

    #[tokio::test]
    async fn checksum_preflight_finishes_async_content_decisions_before_plan_return() {
        let policy = ComparisonPolicy {
            mode: crate::engine::planner::ComparisonMode::Checksum,
            ..ComparisonPolicy::default()
        };
        let mut equal = preflight_sync_scoped_with_content(
            OrderedReconciler::new(
                entries(vec![file("a", 4, 1)]),
                entries(vec![file("a", 4, 2)]),
            ),
            policy,
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
            |_| futures::future::ready(Ok(true)),
            |_source, _destination| async { Ok(true) },
        )
        .await
        .unwrap();
        assert!(matches!(
            equal.reader.next().await.unwrap(),
            Some(SyncOp::Unchanged { source, .. }) if source.path == path("a")
        ));

        let mut changed = preflight_sync_scoped_with_content(
            OrderedReconciler::new(
                entries(vec![file("b", 4, 1)]),
                entries(vec![file("b", 4, 2)]),
            ),
            policy,
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
            |_| futures::future::ready(Ok(true)),
            |_source, _destination| async { Ok(false) },
        )
        .await
        .unwrap();
        assert!(matches!(
            changed.reader.next().await.unwrap(),
            Some(SyncOp::Update { source, .. }) if source.path == path("b")
        ));
    }

    #[tokio::test]
    async fn preflight_integrates_exact_delete_plan_from_same_merge() {
        let source = entries(vec![file("parent/keep", 1, 1)]);
        let destination = entries(vec![
            directory("parent", 0o755),
            file("parent/keep", 1, 1),
            file("remove", 1, 1),
        ]);
        let mut plan = preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            Some(DeletePolicy {
                limit: DeleteLimit::Percentage(100),
                force: false,
            }),
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await
        .unwrap();

        assert_eq!(plan.operations(), 1);
        assert_eq!(plan.eligible_destination_entries(), 3);
        assert_eq!(plan.delete_candidates(), 1);
        let mut replay = plan.delete.take().unwrap().into_replay();
        assert_eq!(
            replay.next_action().await.unwrap(),
            Some(crate::engine::delete_plan::DeleteAction {
                path: path("remove"),
                kind: EntryKind::File,
                identity: None,
            })
        );
        assert_eq!(replay.next_action().await.unwrap(), None);
    }

    #[tokio::test]
    async fn integrated_delete_threshold_fails_before_plan_is_returned() {
        let source = entries(vec![file("keep", 1, 1)]);
        let destination = entries(vec![file("keep", 1, 1), file("remove", 1, 1)]);

        assert!(matches!(
            preflight_sync(
                source,
                destination,
                ComparisonPolicy::default(),
                Some(DeletePolicy {
                    limit: DeleteLimit::Percentage(49),
                    force: false,
                }),
                crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
                |_| true,
            )
            .await,
            Err(ControllerError::DeletePlan(
                DeletePlanError::ThresholdExceeded {
                    eligible_destination_entries: 2,
                    delete_candidates: 1,
                    threshold: 49,
                }
            ))
        ));
    }

    #[tokio::test]
    async fn preflight_journals_source_time_intent_for_post_namespace_finalization() {
        let modified = Timestamp::new(123, 456).unwrap();
        let mut source_directory = directory("parent", 0o755);
        source_directory.modified = modified;
        let destination_directory = source_directory.clone();
        let mut plan = preflight_sync(
            entries(vec![source_directory]),
            entries(vec![destination_directory]),
            ComparisonPolicy {
                preserve_times: true,
                ..ComparisonPolicy::default()
            },
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await
        .unwrap();

        assert!(matches!(
            plan.reader.next().await.unwrap(),
            Some(SyncOp::Unchanged { source, .. }) if source.path == path("parent")
        ));
        assert_eq!(
            plan.finalize.next().await.unwrap(),
            Some(FinalizeMetadata {
                path: path("parent"),
                source_path: path("parent"),
                source_identity: crate::engine::domain::EntryIdentity::from_bytes([7; 32]),
                target: DirectoryTarget::Observed(
                    crate::engine::domain::EntryIdentity::from_bytes([7; 32])
                ),
                preserve_source: true,
                unix_mode: None,
                modified: Some(crate::engine::finalize_journal::TimeIntent::Source),
            })
        );
        assert!(plan.finalize.next().await.unwrap().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runtime_push_commits_delete_before_restoring_parent_metadata() {
        use crate::engine::scan::{EntryMetadataRequest, ScanRequest};
        use crate::engine::scheduler::{ResourceBudget, Scheduler};
        use crate::remote::router::RouterConfig;
        use crate::remote::runtime::{ClientRemoteSession, IncomingRequest, ServerRemoteSession};
        use std::fs::{File, FileTimes, Permissions};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::time::{Duration, SystemTime};

        let source_root = tempfile::TempDir::new().unwrap();
        let destination_root = tempfile::TempDir::new().unwrap();
        let source_parent = source_root.path().join("parent");
        let destination_parent = destination_root.path().join("parent");
        std::fs::create_dir(&source_parent).unwrap();
        std::fs::create_dir(&destination_parent).unwrap();
        std::fs::write(source_parent.join("new"), b"new").unwrap();
        std::fs::write(destination_parent.join("remove"), b"old").unwrap();
        std::fs::set_permissions(&source_parent, Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&destination_parent, Permissions::from_mode(0o755)).unwrap();

        let fixed_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        File::open(&source_parent)
            .unwrap()
            .set_times(FileTimes::new().set_modified(fixed_time))
            .unwrap();
        File::open(&destination_parent)
            .unwrap()
            .set_times(FileTimes::new().set_modified(fixed_time))
            .unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = tokio::io::split(client_io);
        let (server_reader, server_writer) = tokio::io::split(server_io);
        let server = tokio::spawn(async move {
            let mut session =
                ServerRemoteSession::accept(server_reader, server_writer, RouterConfig::default())
                    .await
                    .unwrap();
            let mut tasks = tokio::task::JoinSet::new();
            let mut order = Vec::new();

            while let Some(request) = session.next_fixture_request(&mut tasks).await {
                match request {
                    IncomingRequest::Scan(incoming) => {
                        order.push("scan");
                        let scan = session.scan_handler();
                        tasks.spawn(async move {
                            scan.serve(incoming)
                                .await
                                .map_err(|error| error.to_string())
                        });
                    }
                    IncomingRequest::File(incoming) => {
                        order.push("file");
                        session
                            .file_handler()
                            .unwrap()
                            .serve(incoming)
                            .await
                            .unwrap();
                    }
                    IncomingRequest::Mutation(incoming) => {
                        order.push("mutation");
                        session
                            .mutation_handler()
                            .unwrap()
                            .serve(incoming)
                            .await
                            .unwrap();
                    }
                    IncomingRequest::Metadata(incoming) => {
                        order.push("metadata");
                        session
                            .metadata_handler()
                            .unwrap()
                            .serve(incoming)
                            .await
                            .unwrap();
                    }
                    IncomingRequest::SourceIgnore(_) => panic!("unexpected source ignore request"),
                    IncomingRequest::Hash(_) => panic!("unexpected hash request"),
                    IncomingRequest::FileFetch(_) => panic!("unexpected fetch request"),
                    IncomingRequest::Group(_) => panic!("unexpected group request"),
                    IncomingRequest::Signatures(_) => panic!("unexpected signature request"),
                    IncomingRequest::Xattr(_) => panic!("unexpected xattr request"),
                    IncomingRequest::Acl(_) => panic!("unexpected acl request"),
                    IncomingRequest::BsdFlags(_) => panic!("unexpected bsd flags request"),
                    IncomingRequest::AcquireRoot(_) => panic!("unexpected acquisition request"),
                    IncomingRequest::NamespaceBegin(_) | IncomingRequest::Namespace(_) => {
                        panic!("unexpected namespace request")
                    }
                }
            }
            order
        });

        let session = ClientRemoteSession::connect(
            client_reader,
            client_writer,
            crate::remote::operand::SessionQuery::Destination {
                path: destination_root.path(),
                source: crate::rooted_fs::operand::SourceShape::Directory { basename: None },
                preview: false,
                intent: Default::default(),
            },
            RouterConfig::default(),
        )
        .await
        .unwrap();
        let handle = session.request_handle();
        let scan_request = ScanRequest {
            respect_gitignore: false,
            include_git_dir: true,
            follow_symlinks: false,
            max_depth: None,
            metadata: EntryMetadataRequest {
                unix_mode: true,
                symlink_target: true,
                identity: true,
                hardlink_group: false,
            },
        };
        let namespace = handle.begin_namespace_qualification().await.unwrap();
        let destination = handle.scan(scan_request).await.unwrap();
        let authority =
            crate::endpoint::source_root::SourceRoot::open(source_root.path().to_path_buf())
                .await
                .unwrap();
        let source = authority.entries(scan_request);
        let comparison = ComparisonPolicy {
            preserve_permissions: true,
            preserve_times: true,
            ..ComparisonPolicy::default()
        };
        let plan = preflight_sync(
            source,
            destination,
            comparison,
            Some(DeletePolicy {
                limit: DeleteLimit::Percentage(100),
                force: false,
            }),
            crate::engine::namespace::NamespacePreflight::new(namespace.as_ref()),
            |_| true,
        )
        .await
        .unwrap();
        drop(namespace);

        let executor = SyncExecutor::new(
            crate::endpoint::execution::EndpointPair::Push {
                source: authority,
                destination: handle,
            },
            Scheduler::new(ResourceBudget::default()).unwrap(),
        );
        let controller = SyncController::new(executor, NonZeroUsize::new(4).unwrap());
        let summary = controller.execute(plan).await.unwrap();
        controller.close().await.unwrap();
        drop(controller);
        drop(session);
        let order = server.await.unwrap();

        assert_eq!(order, vec!["scan", "file", "mutation", "metadata"]);
        assert_eq!(summary.planned_operations, 2);
        assert_eq!(summary.main_operations, 1);
        assert_eq!(summary.delete_candidates, 1);
        assert_eq!(summary.deleted_entries, 1);
        assert_eq!(summary.finalized_metadata, 1);
        assert_eq!(summary.files_transferred, 1);
        assert_eq!(
            std::fs::read(destination_parent.join("new")).unwrap(),
            b"new"
        );
        assert!(!destination_parent.join("remove").exists());

        let source_metadata = std::fs::metadata(&source_parent).unwrap();
        let destination_metadata = std::fs::metadata(&destination_parent).unwrap();
        assert_eq!(destination_metadata.mode() & 0o7777, 0o700);
        assert_eq!(destination_metadata.mtime(), source_metadata.mtime());
        assert_eq!(
            destination_metadata.mtime_nsec(),
            source_metadata.mtime_nsec()
        );
    }

    #[tokio::test]
    async fn preflight_detects_source_case_collision_on_case_insensitive_target() {
        let source = entries(vec![
            file("dir/File.txt", 10, 1),
            file("dir/file.txt", 10, 1),
        ]);
        let destination = entries(vec![]);
        let qualification =
            FixedNamespaceQualification(NamespaceSemantics::CASE_AND_NORMALIZATION_FOLDED);

        let err = preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            None,
            crate::engine::namespace::NamespacePreflight::new(&qualification),
            |_| true,
        )
        .await
        .unwrap_err();

        match err {
            ControllerError::Namespace(NamespacePreflightError::Collision(collision)) => {
                assert_eq!(collision.existing, path("dir/File.txt"));
                assert_eq!(collision.colliding, path("dir/file.txt"));
            }
            other => panic!("expected Namespace collision error, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn preflight_detects_source_destination_case_collision_on_case_insensitive_target() {
        let source = entries(vec![file("foo.txt", 10, 1)]);
        let destination = entries(vec![file("FOO.txt", 10, 1)]);
        let qualification =
            FixedNamespaceQualification(NamespaceSemantics::CASE_AND_NORMALIZATION_FOLDED);

        let err = preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            None,
            crate::engine::namespace::NamespacePreflight::new(&qualification),
            |_| true,
        )
        .await
        .unwrap_err();

        match err {
            ControllerError::Namespace(NamespacePreflightError::Collision(collision)) => {
                assert_eq!(collision.existing, path("FOO.txt"));
                assert_eq!(collision.colliding, path("foo.txt"));
            }
            other => panic!("expected Namespace collision error, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn preflight_rejects_unqualified_unicode_normalization_alias() {
        let nfc = "caf\u{e9}.txt";
        let nfd = "cafe\u{301}.txt";
        let source = entries(vec![file(nfd, 10, 1), file(nfc, 10, 1)]);
        let destination = entries(vec![]);
        let qualification =
            FixedNamespaceQualification(NamespaceSemantics::CASE_AND_NORMALIZATION_FOLDED);

        let err = preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            None,
            crate::engine::namespace::NamespacePreflight::new(&qualification),
            |_| true,
        )
        .await
        .unwrap_err();

        assert!(matches!(
            err,
            ControllerError::Namespace(NamespacePreflightError::Ambiguity(_))
        ));
    }

    #[tokio::test]
    async fn preflight_permits_case_differences_on_case_sensitive_target() {
        let source = entries(vec![file("FILE.txt", 10, 1), file("file.txt", 10, 1)]);
        let destination = entries(vec![]);
        let qualification = FixedNamespaceQualification(NamespaceSemantics::BYTE_EXACT);

        let plan = preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            None,
            crate::engine::namespace::NamespacePreflight::new(&qualification),
            |_| true,
        )
        .await
        .unwrap();

        assert_eq!(plan.operations, 2);
    }

    #[tokio::test]
    async fn preflight_rejects_source_directory_replacement_before_subtree_staging() {
        let source = entries(vec![directory("swap", 0o755)]);
        let destination = entries(vec![file("swap", 3, 1)]);
        let err = preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            ControllerError::UnsupportedTypeTransition { .. }
        ));
    }

    #[tokio::test]
    async fn preflight_rejects_non_empty_directory_replacement_without_delete() {
        let source = entries(vec![file("swap", 3, 1)]);
        let destination = entries(vec![directory("swap", 0o755), file("swap/child", 10, 1)]);
        let err = preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await
        .unwrap_err();
        match err {
            ControllerError::NonEmptyDirectoryReplacementRequiresDelete {
                path,
                discarded_entries,
            } => {
                assert_eq!(path, RelativePath::new("swap").unwrap());
                assert_eq!(discarded_entries, 1);
            }
            other => panic!(
                "expected NonEmptyDirectoryReplacementRequiresDelete, got {:?}",
                other
            ),
        }
    }

    #[tokio::test]
    async fn preflight_allows_empty_directory_replacement_without_delete() {
        let source = entries(vec![file("swap", 3, 1)]);
        let destination = entries(vec![directory("swap", 0o755)]);
        let plan = preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await
        .unwrap();
        assert_eq!(plan.operations, 1);
        assert!(plan.delete.is_none());
    }

    #[tokio::test]
    async fn preflight_refuses_nonempty_replacement_even_with_delete() {
        let source = entries(vec![file("swap", 3, 1)]);
        let destination = entries(vec![
            directory("swap", 0o755),
            file("swap/first", 10, 1),
            file("swap/second", 20, 1),
        ]);
        let policy = DeletePolicy {
            limit: crate::engine::delete_plan::DeleteLimit::Unlimited,
            force: false,
        };
        let error = preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            Some(policy),
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            ControllerError::NonEmptyDirectoryReplacementUnsupported {
                discarded_entries: 2,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn preflight_enforces_delete_threshold_for_directory_replacement_descendants() {
        let source = entries(vec![file("swap", 3, 1)]);
        let destination = entries(vec![
            directory("swap", 0o755),
            file("swap/first", 10, 1),
            file("swap/second", 20, 1),
        ]);
        let policy = DeletePolicy {
            limit: crate::engine::delete_plan::DeleteLimit::Count(1),
            force: false,
        };
        let err = preflight_sync(
            source,
            destination,
            ComparisonPolicy::default(),
            Some(policy),
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            ControllerError::DeletePlan(DeletePlanError::CountExceeded {
                delete_candidates: 2,
                limit: 1,
            })
        ));
    }

    #[tokio::test]
    async fn preflight_rejects_directory_replacement_with_protected_descendant() {
        let source = entries(vec![file("swap", 3, 1)]);
        let destination = entries(vec![
            directory("swap", 0o755),
            file("swap/protected", 10, 1),
        ]);
        let err = preflight_sync_scoped(
            source,
            destination,
            ComparisonPolicy::default(),
            Some(DeletePolicy {
                limit: crate::engine::delete_plan::DeleteLimit::Unlimited,
                force: false,
            }),
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
            |dest| dest.path.as_path() != std::path::Path::new("swap/protected"),
        )
        .await
        .unwrap_err();
        match err {
            ControllerError::CannotReplaceDirectoryWithProtectedDescendant { path, descendant } => {
                assert_eq!(path, RelativePath::new("swap").unwrap());
                assert_eq!(descendant, RelativePath::new("swap/protected").unwrap());
            }
            other => panic!(
                "expected CannotReplaceDirectoryWithProtectedDescendant, got {:?}",
                other
            ),
        }
    }

    #[tokio::test]
    async fn preflight_reports_ambiguity_without_qualified_semantics() {
        let source = entries(vec![file("FILE.txt", 10, 1), file("file.txt", 10, 1)]);
        let destination = entries(vec![]);
        let policy = ComparisonPolicy::default();

        let err = preflight_sync(
            source,
            destination,
            policy,
            None,
            crate::engine::namespace::NamespacePreflight::new(&TEST_NAMESPACE),
            |_| true,
        )
        .await
        .unwrap_err();

        assert!(matches!(
            err,
            ControllerError::Namespace(NamespacePreflightError::Ambiguity(_))
        ));
    }
}

#[cfg(test)]
mod finalize_tests;
