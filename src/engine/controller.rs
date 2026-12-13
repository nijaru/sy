use crate::engine::delete_plan::DeleteAction;
use crate::engine::delete_plan::{DeletePlan, DeletePlanError, DeletePolicy, DeleteTracker};
use crate::engine::domain::{
    Entry, EntryIdentity, EntryKind, RelativePath, RemovalOutcome, SyncOp,
};
use crate::engine::finalize_journal::{
    DirectoryTarget, FinalizeJournal, FinalizeJournalError, FinalizeJournalReader, FinalizeMetadata,
};
use crate::engine::plan_journal::{PlanJournal, PlanJournalError, PlanJournalReader};
use crate::engine::planner::{
    finish_content_comparison, plan_entry, ComparisonPolicy, PlanDecision,
};
use crate::engine::reconcile::{EngineError, EntryStream, OrderedReconciler, ReconcileItem};

use crate::engine::planner::{CopiedRootPlan, CopiedRootPolicy, ExecutionPolicy};
use crate::engine::work::WorkItem;
use crate::engine::work::{TransferSummary, WorkResult};
use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
mod workers;
use workers::{dispatch_batch, DirectoryPool, WorkerSet as JoinSet};

/// Completed transfers per adaptive leaf-window sample.
pub(crate) const COMPACT_SAMPLE_FILES: u64 = 128;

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

    /// Workers have returned after their endpoint-owned cleanup. Keep each
    /// failure without recursively wrapping the same diagnostic on every join.
    #[error("{operation}{}", JoinedWorkerFailures(.siblings))]
    JoinedOperations {
        #[source]
        operation: Box<ControllerError>,
        siblings: Vec<JoinedWorkerFailure>,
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

    #[error("destination name collision: cannot respell '{observed}' as '{desired}'; only unchanged single-link regular files without backup, extended metadata, hardlink preservation or source removal are supported")]
    UnsupportedRespell {
        observed: RelativePath,
        desired: RelativePath,
    },

    #[error("cannot safely delete '{0}' on a destination that folds names: the SSH peer does not support spelling-aware deletion protection; upgrade it or omit --delete")]
    LegacySpellingDelete(RelativePath),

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

    #[error("unsupported type transition at '{path}': cannot replace non-empty directory ({discarded_entries} entries); non-empty directory replacement is not supported")]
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
    file_page_compatible: bool,
    has_deep_directory_creates: bool,
    first_create: Option<RelativePath>,
    operations: u64,
    delete: Option<DeletePlan>,
    execution_policy: ExecutionPolicy,
    copied_root: CopiedRootPolicy,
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

    pub(crate) const fn planned_file_creates(&self) -> u64 {
        self.semantic_summary.files_created
    }

    #[cfg(feature = "ssh")]
    pub(crate) const fn planned_file_updates(&self) -> u64 {
        self.semantic_summary.files_updated
    }

    #[cfg(feature = "ssh")]
    pub(crate) const fn supports_file_pages(&self, directory_pages: bool) -> bool {
        self.file_page_compatible && (!self.has_directory_operations || directory_pages)
    }

    pub(crate) const fn planned_directory_creates(&self) -> u64 {
        self.semantic_summary.dirs_created
    }

    pub(crate) const fn has_deep_directory_creates(&self) -> bool {
        self.has_deep_directory_creates
    }

    pub fn eligible_destination_entries(&self) -> u64 {
        self.delete
            .as_ref()
            .map_or(0, DeletePlan::eligible_destination_entries)
    }

    /// Metadata intent for a copied basename, not a comparison against OLD.
    pub fn copied_root_preservation(&self, present: Option<bool>) -> ExecutionPolicy {
        present
            .map(|present| self.copied_root.final_preservation(present))
            .unwrap_or_default()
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
/// `delete_in_scope` also protects a literal OLD during spelling convergence.
/// Keeping scope policy here lets excluded destination subtrees protect candidate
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
/// source-absent. `delete_in_scope` defines which destination entries are in
/// scope for deletion or a change to their literal spelling.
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
            stop: PreflightStop::default(),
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
    pub stop: PreflightStop,
}

/// One stop signal for the discovery producers owned by preflight.
#[derive(Clone, Default)]
pub struct PreflightStop(Option<tokio::sync::watch::Receiver<bool>>);

impl PreflightStop {
    pub fn channel() -> (tokio::sync::watch::Sender<bool>, Self) {
        let (sender, receiver) = tokio::sync::watch::channel(false);
        (sender, Self(Some(receiver)))
    }

    pub fn watch(&self, entries: EntryStream) -> EntryStream {
        match self.0.clone() {
            Some(mut receiver) => entries.interruptible(async move {
                if receiver.wait_for(|stopped| *stopped).await.is_err() {
                    // A closed sender that never requested a stop is not a stop.
                    std::future::pending::<()>().await;
                }
            }),
            None => entries,
        }
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.0.as_ref().is_some_and(|stop| *stop.borrow())
    }

    fn check(&self) -> Result<()> {
        if self.is_stopped() {
            return Err(ControllerError::Cancelled { removed_sources: 0 });
        }
        Ok(())
    }
}

/// Completed SOURCE discovery and the bounded parent hints from that capture.
/// It is planning input only, not authority to publish or retire a name.
pub struct CapturedSource {
    entries: EntryStream,
    parents: crate::engine::namespace::ScannedParents,
}

impl CapturedSource {
    pub fn with_destination(
        self,
        destination: EntryStream,
        scope: crate::engine::domain::SyncScope,
    ) -> OrderedReconciler {
        OrderedReconciler::with_scope(self.entries, destination, scope)
            .with_source_parents(self.parents)
    }
}

/// Capture SOURCE before OLD discovery completes, without holding any native
/// scan worker past EOF or an early capture error.
pub async fn capture_push_source(
    mut source: EntryStream,
    collect_parents: bool,
    mut observe: impl FnMut(&Entry),
) -> Result<CapturedSource> {
    use crate::engine::reconcile::Side;
    let mut parents = if collect_parents {
        crate::engine::namespace::ScannedParents::collecting()
    } else {
        crate::engine::namespace::ScannedParents::default()
    };
    if let Err(source_error) = source
        .capture(|entry| {
            observe(entry);
            if collect_parents {
                parents.observe_source_directory(entry);
            }
        })
        .await
    {
        let operation = EngineError::Endpoint {
            side: Side::Source,
            source: source_error,
        };
        return match source.close().await {
            Ok(()) => Err(operation.into()),
            Err(source) => Err(ControllerError::PreflightDrain {
                operation: Box::new(operation.into()),
                drain: EngineError::Endpoint {
                    side: Side::Source,
                    source,
                },
            }),
        };
    }
    Ok(CapturedSource {
        entries: source,
        parents,
    })
}

pub async fn preflight_with_options<F, Fut, D, DFut>(
    mut reconciler: OrderedReconciler,
    options: PlanOptions,
    mut namespace: crate::engine::namespace::NamespacePreflight<'_>,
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
    let stop = options.stop.clone();
    let result = collect_preflight_plan(
        &mut reconciler,
        options,
        &mut namespace,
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
            backup_preflight::complete(plan, detector, &namespace, &stop).await
        }
    }
}

mod backup_preflight;
mod directory_window;
mod preflight_reads;
use directory_window::{DirectoryGrouping, DirectoryJob, DirectorySlotKey, DirectoryWindow};

async fn collect_preflight_plan<F, Fut, D, DFut>(
    reconciler: &mut OrderedReconciler,
    options: PlanOptions,
    namespace: &mut crate::engine::namespace::NamespacePreflight<'_>,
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
        stop,
    } = options;
    let qualification = namespace.destination;
    let collect_new_parents = namespace.prime_new_parents
        && !policy.existing_only
        && !reconciler.is_selected_leaf()
        && qualification.wants_new_parents();
    let new_parents = reconciler
        .capture_inputs(
            policy.mode == crate::engine::planner::ComparisonMode::Checksum,
            collect_new_parents,
        )
        .await?;
    if let Some(parents) = new_parents.and_then(|parents| parents.into_paths()) {
        stop.check()?;
        let primed = qualification.prime_new_parents(parents, &stop).await;
        stop.check()?;
        primed?;
    } else if let Some(parents) = std::mem::take(&mut namespace.scanned_parents).into_paths() {
        stop.check()?;
        let primed = qualification.prime_scanned_parents(parents, &stop).await;
        stop.check()?;
        primed?;
    }
    let spelling = (namespace.tree_spelling.is_some()
        && !reconciler.is_selected_leaf()
        && qualification.checks_tree_spelling())
    .then_some(super::reconcile::SpellingScope {
        qualification,
        protect_retained: delete_policy.is_some(),
    });
    let mut journal = PlanJournal::buffered();
    let mut finalize = FinalizeJournal::new().await?;
    let execution_policy = ExecutionPolicy {
        preserve_permissions: policy.preserve_permissions,
        preserve_times: policy.preserve_times,
    };
    // A selected leaf scan cannot authorize mirror deletion. In particular,
    // filtering its SOURCE name may leave a differently named OLD visible.
    let mut delete = match delete_policy {
        Some(policy) if !reconciler.is_selected_leaf() => Some(DeleteTracker::new(policy).await?),
        _ => None,
    };
    let mut collision_detector = crate::engine::namespace::NamespaceCollisionDetector::new();
    let backups_enabled = namespace.backup.is_some();
    let mut operations = 0_u64;
    let mut semantic_summary = SyncSummary::default();
    let mut has_directory_operations = false;
    let mut file_page_compatible = true;
    let mut has_deep_directory_creates = false;
    let mut first_create = None;
    let mut active_replaced_dir: Option<(RelativePath, u64)> = None;
    let mut unsupported_nonempty = None;
    // Unchanged directories with no optional preservation (xattrs/ACL/flags)
    // only need finalization if a descendant is mutated. Track clean ancestors
    // in O(depth) memory and flush them in preorder upon the first mutation.
    let mut clean_dirs: Vec<(SyncOp, Option<FinalizeMetadata>)> = Vec::new();

    let pipeline = reconciler.preflight_window.get() > 1
        && (delete.is_some() || policy.mode == crate::engine::planner::ComparisonMode::Checksum);
    let mut reads = preflight_reads::ReadWindow::new(policy, delete.is_some());
    loop {
        let (item, observed) = if pipeline && active_replaced_dir.is_none() {
            if reads.ready.is_empty() {
                Box::pin(reads.fill(
                    reconciler,
                    spelling,
                    &stop,
                    &mut plan_in_scope,
                    &mut delete_in_scope,
                    &mut compare_content,
                ))
                .await?;
            }
            let Some(next) = reads.ready.pop_front() else {
                break;
            };
            next
        } else {
            let Some(item) = reconciler
                .next_planned(spelling, &stop, &mut plan_in_scope)
                .await?
            else {
                break;
            };
            (item, preflight_reads::Observations::default())
        };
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
            ReconcileItem::Matched {
                source,
                respell: true,
                ..
            } => &source.path,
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
                    let in_scope =
                        !destination.is_protected() && delete_in_scope(&destination).await?;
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

        let mut policy = policy;
        let mut pending_dir_finalize: Option<FinalizeMetadata> = None;
        let mut respell_to = None;
        let decision = match item {
            ReconcileItem::SourceOnly {
                source,
                destination_path,
            } => {
                if let Some(delete) = &mut delete {
                    delete.observe_source_only(&source).await?;
                }
                if !reconciler
                    .source_in_scope(&source, &mut plan_in_scope)
                    .await?
                {
                    // A retained name is not an output, but without a native
                    // join it can still constrain mirror deletion. Don't guess
                    // that a differently spelled original slot is unrelated.
                    if delete.is_some() && !reconciler.redundant_retention(&source).await? {
                        collision_detector
                            .record(&destination_path, qualification)
                            .await?;
                    }
                    continue;
                }
                collision_detector
                    .record(&destination_path, qualification)
                    .await?;
                if !policy.existing_only {
                    if backups_enabled {
                        collision_detector
                            .record_source_claim(&destination_path)
                            .await?;
                    }
                    if source.is_directory() {
                        collision_detector
                            .qualify_directory(&destination_path, qualification)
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
                respell,
            } => {
                let old_protected = destination.is_protected()
                    || (respell && !delete_in_scope(&destination).await?);
                let protected = source.is_protected() || old_protected;
                let selected = match observed.selected {
                    Some(selected) => selected,
                    None => {
                        reconciler
                            .source_in_scope(&source, &mut plan_in_scope)
                            .await?
                    }
                };
                if selected
                    && destination.is_protected()
                    && !policy.existing_only
                    && !policy.ignore_existing
                {
                    qualification
                        .qualify_output(&destination.path, source.kind, source.size)
                        .await?;
                }
                if let Some(delete) = &mut delete {
                    // A pruned SOURCE directory still owns this name even if
                    // OLD is a regular file or a symlink. An out-of-scope
                    // matched OLD directory also protects all its descendants.
                    let mut logical;
                    let tracked = if respell {
                        logical = destination.clone();
                        logical.path = source.path.clone();
                        &logical
                    } else {
                        &destination
                    };
                    let in_scope = !protected
                        && (selected || !(source.is_directory() || destination.is_directory()))
                        && match observed.in_scope {
                            Some(eligible) => eligible,
                            None => delete_in_scope(tracked).await?,
                        };
                    delete.observe_matched(tracked, in_scope).await?;
                }
                if !respell || !selected || old_protected {
                    // Kept destination names still constrain selected siblings.
                    collision_detector
                        .record(&destination.path, qualification)
                        .await?;
                    if backups_enabled {
                        collision_detector
                            .record_source_claim(&destination.path)
                            .await?;
                    }
                }
                if !selected || old_protected {
                    continue;
                }
                if respell {
                    respell_to = Some((source.path.clone(), destination.path.clone()));
                }
                if !policy.ignore_existing {
                    policy.destination_mtime =
                        qualification.destination_mtime(&destination.path).await?;
                }
                if source.is_directory() && destination.is_directory() {
                    collision_detector
                        .qualify_directory(&destination.path, qualification)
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
                    let in_scope = match observed.in_scope {
                        Some(eligible) => eligible,
                        None => {
                            !destination.is_protected() && delete_in_scope(&destination).await?
                        }
                    };
                    if delete
                        .observe_destination_only(&destination, in_scope)
                        .await?
                    {
                        if namespace.legacy_spelling_peer {
                            use crate::engine::namespace::NamespaceParent;
                            let parent = destination
                                .path
                                .parent()
                                .map_or(NamespaceParent::Root, NamespaceParent::Directory);
                            if !qualification.qualify(parent).await?.is_byte_exact() {
                                return Err(ControllerError::LegacySpellingDelete(
                                    destination.path,
                                ));
                            }
                        }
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
                let contents_equal = match observed.equal {
                    Some(equal) => equal,
                    None => compare_content(source.clone(), destination.clone()).await?,
                };
                finish_content_comparison(source, destination, contents_equal, policy)
            }
        };
        let operation = if let Some((desired_path, observed)) = respell_to {
            match operation {
                SyncOp::Skip { .. } => {
                    collision_detector.record(&observed, qualification).await?;
                    if backups_enabled {
                        collision_detector.record_source_claim(&observed).await?;
                    }
                    operation
                }
                SyncOp::Unchanged {
                    source,
                    destination:
                        destination @ Entry {
                            identity: Some(expected),
                            ..
                        },
                    ..
                } if namespace.tree_spelling == Some(true)
                    && !backups_enabled
                    && source.is_file()
                    && source.identity.is_some()
                    && destination.is_file() =>
                {
                    qualification
                        .prove_tree_spelling(&destination.path, &desired_path, expected)
                        .await?;
                    qualification
                        .qualify_output(&desired_path, source.kind, source.size)
                        .await?;
                    qualification
                        .qualify_namespace_write(&destination.path)
                        .await?;
                    collision_detector
                        .record(&desired_path, qualification)
                        .await?;
                    SyncOp::Respell {
                        source,
                        destination,
                        desired_path,
                    }
                }
                _ => {
                    return Err(ControllerError::UnsupportedRespell {
                        observed,
                        desired: desired_path,
                    })
                }
            }
        } else {
            operation
        };
        if backups_enabled {
            match &operation {
                SyncOp::Update { destination, .. } | SyncOp::Replace { destination, .. }
                    if destination.is_symlink() =>
                {
                    return Err(ControllerError::backend(
                        "backup preflight",
                        super::link::LinkError::SymlinkOverwriteBackup(destination.path.clone()),
                    ));
                }
                _ => {}
            }
        }
        if matches!(
            operation,
            SyncOp::Create { .. }
                | SyncOp::Update { .. }
                | SyncOp::Replace { .. }
                | SyncOp::Metadata { .. }
        ) {
            let source = operation.source();
            qualification
                .qualify_output(operation.path(), source.kind, source.size)
                .await?;
        }
        if matches!(
            operation,
            SyncOp::Create { .. } | SyncOp::Update { .. } | SyncOp::Replace { .. }
        ) {
            qualification
                .qualify_namespace_write(operation.path())
                .await?;
        }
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
                qualification
                    .qualify_directory_replacement(&destination.path)
                    .await?;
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
        if operation.source().is_directory()
            && ((is_unchanged && !retain_unchanged_leaves)
                || (is_skip && pending_dir_finalize.is_some()))
        {
            // Retained metadata needs neither access preparation nor replay
            // unless descendant work may actually affect this directory.
            clean_dirs.push((operation, pending_dir_finalize));
            continue;
        }
        if !is_skip && (!is_unchanged || retain_unchanged_leaves) && !clean_dirs.is_empty() {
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
        if !has_deep_directory_creates
            && operation.source().is_directory()
            && matches!(operation, SyncOp::Create { .. })
        {
            has_deep_directory_creates = operation.path().as_path().components().nth(11).is_some();
        }
        // Both names already participated in collision checking. Execution
        // needs neither the unchanged leaf nor a placeholder journal record.
        if retain_unchanged_leaves || operation.source().is_directory() || !is_unchanged {
            // Page execution lowers every journaled leaf to a file transfer.
            // Semantic counts alone also include metadata changes and respells.
            if !operation.source().is_directory() {
                file_page_compatible &= match &operation {
                    SyncOp::Create { source, .. } => source.is_file(),
                    SyncOp::Update {
                        source,
                        destination,
                    } => source.is_file() && destination.is_file(),
                    _ => false,
                };
            }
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
            file_page_compatible,
            has_deep_directory_creates,
            first_create,
            operations,
            delete,
            execution_policy,
            copied_root: CopiedRootPolicy {
                allow_create: !policy.existing_only,
                allow_update: !policy.ignore_existing,
                preservation: execution_policy,
            },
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

    while let Some(record) = reader.next_record().await? {
        let operation = record.operation;
        if let HardlinkPreflight::Ready(catalogue) = &hardlinks {
            if let Some(key) = operation.source().hardlink_group.filter(|_| {
                operation.source().is_file() && !matches!(operation, SyncOp::Skip { .. })
            }) {
                let group = crate::engine::hardlink_runtime::HardlinkGroupPlan::new(
                    catalogue,
                    &reader,
                    *key.as_bytes(),
                )
                .await?;
                if group.members().await?.first_position().await? == record.position {
                    let (_, intent) = group.intent().await?;
                    let mut members = group.members().await?;
                    while let Some(member) = members.next().await? {
                        if intent.canonical_source && matches!(member, SyncOp::Unchanged { .. }) {
                            // These paths need replacement to restore the source
                            // topology, even though their individual bytes match.
                            preview.files_updated =
                                checked_add(preview.files_updated, 1, "preview hardlink repair")?;
                            diff_detail(PreviewOp::RepairHardlink(member.path()));
                        } else {
                            diff_detail(PreviewOp::Operation(&member));
                            record_preview_operation(&mut preview, &member)?;
                        }
                    }
                }
                continue;
            }
        }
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
    RepairHardlink(&'a RelativePath),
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

    #[doc(hidden)]
    fn uses_directory_chains(&self) -> bool {
        false
    }
    #[doc(hidden)]
    fn execute_directory_chain(
        &self,
        _items: Vec<WorkItem<Self::Action>>,
    ) -> impl Future<Output = std::result::Result<Vec<EntryIdentity>, Self::Error>> + Send {
        async { unreachable!("executor did not enable directory chains") }
    }

    /// Pages contain independent root children, never ancestor chains.
    #[doc(hidden)]
    fn directory_page_size(&self) -> Option<NonZeroUsize> {
        None
    }
    /// Finalization alone may group siblings below the root.
    #[doc(hidden)]
    fn nested_finalize_page_size(&self) -> Option<NonZeroUsize> {
        None
    }
    #[doc(hidden)]
    fn execute_directory_page(
        &self,
        _items: Vec<WorkItem<Self::Action>>,
    ) -> impl Future<Output = std::result::Result<Vec<EntryIdentity>, Self::Error>> + Send {
        async { unreachable!("executor did not enable directory pages") }
    }
    #[doc(hidden)]
    fn execute_finalize_page(
        &self,
        _items: Vec<FinalizeMetadata>,
    ) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send {
        async { unreachable!("executor did not enable directory pages") }
    }

    /// Only for sealed pure creates after directory preparation.
    #[doc(hidden)]
    fn file_page_size(&self) -> Option<NonZeroUsize> {
        None
    }
    #[doc(hidden)]
    fn execute_file_page(
        self: Arc<Self>,
        _items: Vec<WorkItem<Self::Action>>,
    ) -> impl Future<Output = Vec<std::result::Result<WorkResult, Self::Error>>> + Send {
        async { unreachable!("executor did not enable file pages") }
    }

    /// Both source and destination parents form the batch key (selected leaf
    /// operands can have different names). None uses the ordinary executor.
    fn directory_batch_key<'a>(
        &self,
        _action: &'a Self::Action,
    ) -> Option<(&'a std::path::Path, &'a std::path::Path)> {
        None
    }
    /// Upper bound on concurrently useful dedicated batch workers.
    fn directory_batch_workers(&self, window: usize) -> usize {
        window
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

    fn prepare_copied_root(
        &self,
        _policy: CopiedRootPolicy,
        _has_create_or_delete: bool,
    ) -> impl Future<Output = std::result::Result<Option<CopiedRootPlan>, Self::Error>> + Send {
        async { Ok(None) }
    }

    fn finalize_copied_root(
        &self,
        _root: CopiedRootPlan,
    ) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send {
        async { Ok(()) }
    }

    fn prepare_existing_directory(
        &self,
        source: &Entry,
        path: &RelativePath,
        expected: EntryIdentity,
        allow_narrow: bool,
    ) -> impl Future<Output = std::result::Result<EntryIdentity, Self::Error>> + Send;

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
    fn uses_finalize_chains(&self) -> bool {
        false
    }
    fn execute_finalize_chain(
        &self,
        items: Vec<FinalizeMetadata>,
    ) -> impl Future<Output = std::result::Result<(), Self::Error>> + Send {
        async move {
            for item in items {
                self.execute_finalize(item).await?;
            }
            Ok(())
        }
    }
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
    compact_start: bool,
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
            compact_start: false,
        }
    }

    #[cfg(feature = "ssh")]
    pub(crate) fn with_compact_start(mut self, enabled: bool) -> Self {
        self.compact_start = enabled;
        self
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
        let compact_start = self.compact_start;
        run.worker = Some(tokio::spawn(async move {
            let operation = execution.execute_inner(plan, compact_start).await;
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

    async fn execute_inner(&self, plan: SyncPlan, compact_start: bool) -> Result<SyncSummary> {
        self.check_active()?;
        let SyncPlan {
            mut reader,
            mut hardlinks,
            mut finalize,
            semantic_summary,
            has_directory_operations,
            has_deep_directory_creates: _,
            file_page_compatible: _,
            first_create,
            operations,
            delete,
            execution_policy,
            copied_root: copied_root_policy,
        } = plan;
        hardlinks.revalidate(&reader).await?;
        self.check_active()?;
        let delete_candidates = delete.as_ref().map_or(0, DeletePlan::delete_candidates);
        let copied_root = self
            .executor
            .prepare_copied_root(
                copied_root_policy,
                first_create.is_some() || delete_candidates != 0,
            )
            .await
            .map_err(|error| ControllerError::backend("copied directory preparation", error))?;
        let mut summary = SyncSummary {
            planned_operations: operations,
            delete_candidates,
            ..semantic_summary
        };
        let runtime_finalize = if has_directory_operations {
            self.prepare_directories(&mut reader, &mut finalize, execution_policy, &mut summary)
                .await?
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

        let mut leaf_window = workers::LeafWindow::new(self.max_in_flight, compact_start);
        let main_result: Result<()> = async {
            if let Some(size) = self.executor.file_page_size() {
                // Directory windows may be wider than the literal byte budget.
                let flight = self
                    .max_in_flight
                    .get()
                    .min(crate::protocol::fetch_page::FLIGHT);
                loop {
                    while workers.len() >= flight {
                        collect_one::<E>(&mut workers, &mut summary).await?;
                    }
                    self.check_active()?;
                    let mut page = Vec::with_capacity(size.get());
                    while page.len() < size.get() {
                        let Some(op) = reader.next().await? else {
                            break;
                        };
                        if op.source().is_directory() {
                            // Already prepared and recorded for postorder finalization.
                            continue;
                        }
                        let item = self
                            .executor
                            .lower(op, execution_policy)
                            .map_err(|error| ControllerError::backend("page preparation", error))?
                            .ok_or_else(|| ControllerError::Worker("missing page action".into()))?;
                        page.push(item);
                    }
                    if page.is_empty() {
                        break;
                    }
                    summary.main_operations =
                        checked_add(summary.main_operations, page.len() as u64, "main operation")?;
                    let executor = Arc::clone(&self.executor);
                    workers.spawn_page(async move { executor.execute_file_page(page).await });
                }
                while !workers.is_empty() {
                    collect_one::<E>(&mut workers, &mut summary).await?;
                }
                return Ok(());
            }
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
                let respell = matches!(operation, SyncOp::Respell { .. });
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
                // The literal proof brackets a stable parent view. Drain our
                // own sibling work before it; external changes still fail closed.
                if respell {
                    while !workers.is_empty() {
                        collect_one::<E>(&mut workers, &mut summary).await?;
                    }
                }
                // Keep unchanged-entry preservation/receipt work ordered.
                if unchanged || respell {
                    let result = self
                        .executor
                        .execute(main)
                        .await
                        .map_err(|error| ControllerError::backend("execution", error))?;
                    record_work_result(&mut summary, result)?;
                    continue;
                }
                while workers.len() >= leaf_window.limit(summary.files_transferred) {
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
        if let Some(root) = copied_root {
            self.executor
                .finalize_copied_root(root)
                .await
                .map_err(|error| {
                    ControllerError::backend("copied directory finalization", error)
                })?;
            self.check_active()?;
        }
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
        let phase = crate::engine::directory::DirectoryPhase::new(self.max_in_flight.get());
        let group = match self.executor.nested_finalize_page_size() {
            Some(size) => DirectoryGrouping::NestedSiblings(size.get()),
            None => DirectoryGrouping::new(
                self.executor.uses_finalize_chains(),
                self.executor.directory_page_size(),
            ),
        };
        let mut window = DirectoryWindow::for_execution(self.max_in_flight.get(), group);
        let mut deferred = None;
        let result = async {
            let mut end = false;
            while !end || !window.is_empty() {
                let wait = end || !window.has_room();
                window.pump(&phase, || self.check_active(), wait).await?;
                while window.pop_done().is_some() {}
                if end || !window.has_room() {
                    continue;
                }
                self.check_active()?;
                let metadata = match deferred.take() {
                    Some(item) => Some(item),
                    None => finalize.next().await?,
                };
                let Some(metadata) = metadata else {
                    end = true;
                    continue;
                };
                let executor = Arc::clone(&self.executor);
                let mut key = DirectorySlotKey::new(&metadata);
                let path = metadata.path.clone();
                let mut tail: Vec<FinalizeMetadata> = Vec::new();
                if group.can_finalize(&metadata) {
                    while tail.len() < group.limit() - 1 {
                        let Some(next) = finalize.next().await? else {
                            break;
                        };
                        if !group.can_finalize(&next)
                            || !group.related(&next.path, &key.path)
                            || !window.extend_key(&mut key, &next)
                        {
                            deferred = Some(next);
                            break;
                        }
                        key.extend_finalize(group, &next.path);
                        tail.push(next);
                    }
                }
                let error = move |error| ControllerError::CommittedDirectoryFinalization {
                    path,
                    source: Box::new(error),
                };
                let job = if tail.is_empty() {
                    DirectoryJob::Waiting(Box::pin(async move {
                        executor.execute_finalize(metadata).await.map_err(error)
                    }))
                } else {
                    DirectoryJob::Waiting(Box::pin(async move {
                        let items = std::iter::once(metadata).chain(tail).collect();
                        if group.is_page() {
                            executor
                                .execute_finalize_page(items)
                                .await
                                .map_err(|cause| {
                                    ControllerError::backend(
                                        "committed directory page finalization",
                                        cause,
                                    )
                                })
                        } else {
                            executor.execute_finalize_chain(items).await.map_err(error)
                        }
                    }))
                };
                window.push(key, job);
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            self.executor.cancel_mutations();
        }
        let result = window.drain(result).await;
        // Count admitted successes even when a failed predecessor withheld
        // their receipts from the ordered prefix.
        let count = checked_add(
            summary.finalized_metadata,
            window.completed(),
            "finalized metadata",
        )
        .map(|finalized| summary.finalized_metadata = finalized);
        combine_owned_result(
            combine_owned_result(result, count),
            phase.finish().await.map_err(|error| {
                ControllerError::backend("local directory finalization worker shutdown", error)
            }),
        )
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
        let mut next_operation = None;
        let group = DirectoryGrouping::new(
            self.executor.uses_directory_chains(),
            self.executor.directory_page_size(),
        );
        // Sibling pages create under one native parent. Its creation lock
        // serializes receipts; keep network flight independent of the writer.
        let workers = if matches!(group, DirectoryGrouping::Siblings(_)) {
            1
        } else {
            self.max_in_flight.get()
        };
        let phase = crate::engine::directory::DirectoryPhase::new(workers);
        let mut destination_prepared = false;
        let mut window = DirectoryWindow::for_execution(self.max_in_flight.get(), group);
        let result: Result<()> = async {
            let mut end = false;
            while !end || !window.is_empty() {
                let wait = end || !window.has_room();
                window.pump(&phase, || self.check_active(), wait).await?;
                while let Some(done) = window.pop_done() {
                    match done {
                        PreparedDirectories::One(record) => {
                            runtime_finalize.append(&record).await?
                        }
                        PreparedDirectories::Group(records) => {
                            for record in records {
                                runtime_finalize.append(&record).await?;
                            }
                        }
                    }
                }
                if end || !window.has_room() {
                    continue;
                }
                self.check_active()?;
                let operation = match next_operation.take() {
                    Some(operation) => Some(operation),
                    None => reader.next_directory_prep().await?,
                };
                let Some(operation) = operation else {
                    end = true;
                    continue;
                };
                if !destination_prepared && matches!(operation, SyncOp::Create { .. }) {
                    self.executor
                        .prepare_destination_for_create(operation.path())
                        .await
                        .map_err(|error| {
                            ControllerError::backend("destination acquisition", error)
                        })?;
                    destination_prepared = true;
                }
                let directory = if next_directory
                    .as_ref()
                    .is_some_and(|r| &r.path == operation.path())
                {
                    let record = next_directory.take();
                    next_directory = finalize.next_forward().await?;
                    record
                } else {
                    None
                };
                if !operation.source().is_directory() {
                    if directory.is_some() {
                        return Err(ControllerError::InvalidDirectoryReceipt(
                            operation.path().clone(),
                        ));
                    }
                    // Leaf work starts only after this entire preparation pass drains.
                    continue;
                }
                let path = operation.path().clone();
                let source = operation.source().clone();
                let main = self
                    .executor
                    .lower(operation, policy)
                    .map_err(|error| ControllerError::backend("directory preparation", error))?;
                let Some(record) = directory else {
                    if main.is_some() {
                        return Err(ControllerError::InvalidDirectoryReceipt(path));
                    }
                    continue;
                };
                let mut key = DirectorySlotKey::new(&record);
                let job = match (main, record.target) {
                    (Some(main), DirectoryTarget::Create)
                        if self.executor.is_directory_action(main.action()) =>
                    {
                        let mut children = Vec::new();
                        if group.accepts(&path) {
                            // PUSH chains are a direct descent. Pages are
                            // independent root children in a sealed shallow plan.
                            let mut previous = &path;
                            while children.len() < group.limit() - 1 {
                                let Some(child) = reader.next_directory_prep().await? else {
                                    break;
                                };
                                let child_path = child.path();
                                let record = next_directory.as_ref().filter(|record| {
                                    &record.path == child_path
                                        && record.target == DirectoryTarget::Create
                                });
                                if !matches!(child, SyncOp::Create { .. })
                                    || !child.source().is_directory()
                                    || !group.accepts(child_path)
                                    || !group.related(previous, child_path)
                                    || !record
                                        .is_some_and(|record| window.extend_key(&mut key, record))
                                {
                                    next_operation = Some(child);
                                    break;
                                }
                                let child_path = child_path.clone();
                                let child_work = self
                                    .executor
                                    .lower(child, policy)
                                    .map_err(|error| {
                                        ControllerError::backend("directory preparation", error)
                                    })?
                                    .filter(|item| self.executor.is_directory_action(item.action()))
                                    .ok_or_else(|| {
                                        ControllerError::InvalidDirectoryReceipt(child_path.clone())
                                    })?;
                                let child_record = next_directory
                                    .take()
                                    .expect("matched next directory record");
                                next_directory = finalize.next_forward().await?;
                                children.push((child_work, child_record));
                                previous = &children.last().expect("just pushed child").1.path;
                            }
                        }
                        let count = 1 + children.len();
                        summary.main_operations =
                            checked_add(summary.main_operations, count as u64, "main operation")?;
                        let executor = Arc::clone(&self.executor);
                        if children.is_empty() {
                            // Keep the scalar job's allocation independent of
                            // the larger chain future on the common path.
                            DirectoryJob::Waiting(Box::pin(async move {
                                let outcome = executor.execute(main).await.map_err(|error| {
                                    ControllerError::backend("directory preparation", error)
                                })?;
                                let WorkResult::DirectoryPrepared(identity) = outcome else {
                                    return Err(ControllerError::InvalidDirectoryReceipt(path));
                                };
                                Ok(PreparedDirectories::One(with_prepared_identity(
                                    record, identity,
                                )))
                            }))
                        } else {
                            DirectoryJob::Waiting(Box::pin(async move {
                                let (items, records): (Vec<_>, Vec<_>) =
                                    std::iter::once((main, record)).chain(children).unzip();
                                let identities = if matches!(group, DirectoryGrouping::Siblings(_))
                                {
                                    executor.execute_directory_page(items).await
                                } else {
                                    executor.execute_directory_chain(items).await
                                }
                                .map_err(|error| {
                                    ControllerError::backend("directory group preparation", error)
                                })?;
                                if identities.len() != records.len() {
                                    return Err(ControllerError::InvalidDirectoryReceipt(path));
                                }
                                Ok(PreparedDirectories::Group(
                                    records
                                        .into_iter()
                                        .zip(identities)
                                        .map(|(record, identity)| {
                                            with_prepared_identity(record, identity)
                                        })
                                        .collect(),
                                ))
                            }))
                        }
                    }
                    (None, DirectoryTarget::Observed(expected)) if record.unix_mode.is_some() => {
                        let executor = Arc::clone(&self.executor);
                        let allow_narrow = record.preserve_source;
                        DirectoryJob::Waiting(Box::pin(async move {
                            let identity = executor
                                .prepare_existing_directory(&source, &path, expected, allow_narrow)
                                .await
                                .map_err(|error| {
                                    ControllerError::backend("directory preparation", error)
                                })?;
                            Ok(PreparedDirectories::One(with_prepared_identity(
                                record, identity,
                            )))
                        }))
                    }
                    (None, DirectoryTarget::Observed(_)) => {
                        DirectoryJob::Done(PreparedDirectories::One(record))
                    }
                    _ => return Err(ControllerError::InvalidDirectoryReceipt(path)),
                };
                window.push(key, job);
            }
            if let Some(record) = next_directory.take() {
                return Err(ControllerError::InvalidDirectoryReceipt(record.path));
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            self.executor.cancel_mutations();
        }
        combine_owned_result(
            window.drain(result).await,
            phase.finish().await.map_err(|error| {
                ControllerError::backend("local directory preparation worker shutdown", error)
            }),
        )?;
        Ok(runtime_finalize.seal().await?)
    }
}

enum PreparedDirectories {
    One(FinalizeMetadata),
    Group(Vec<FinalizeMetadata>),
}

fn chain_path_fits(path: &RelativePath, wire_max: usize) -> bool {
    // Allow for a length and count on top of native path components; the
    // wire encoder independently applies the exact byte limit.
    path.as_path().as_os_str().as_encoded_bytes().len() <= (wire_max - 2) / 3
}

fn with_prepared_identity(
    mut record: FinalizeMetadata,
    identity: crate::engine::domain::EntryIdentity,
) -> FinalizeMetadata {
    record.target = DirectoryTarget::Observed(identity);
    record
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

#[derive(Debug, thiserror::Error)]
pub enum JoinedWorkerFailure {
    #[error("joined sibling operation also failed: {0}")]
    Operation(ControllerError),
    #[error("owned worker drain also failed: {0}")]
    Drain(ControllerError),
}

struct JoinedWorkerFailures<'a>(&'a [JoinedWorkerFailure]);

impl std::fmt::Display for JoinedWorkerFailures<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for error in self.0 {
            write!(formatter, "; {error}")?;
        }
        Ok(())
    }
}

async fn join_failed_workers<E: std::error::Error + Send + Sync + 'static>(
    workers: &mut JoinSet<std::result::Result<WorkResult, E>>,
    error: ControllerError,
) -> ControllerError {
    let mut transfers = 0;
    let mut siblings = Vec::new();
    while let Some(result) = workers.join_next().await {
        match result {
            Ok(Ok(WorkResult::Transfer(_))) => transfers += 1,
            Ok(Ok(WorkResult::Metadata | WorkResult::DirectoryPrepared(_))) => {}
            Ok(Err(secondary)) => siblings.push(JoinedWorkerFailure::Operation(
                ControllerError::backend("execution", secondary),
            )),
            Err(secondary) => siblings.push(JoinedWorkerFailure::Drain(secondary)),
        }
    }
    let error = if siblings.is_empty() {
        error
    } else {
        ControllerError::JoinedOperations {
            operation: Box::new(error),
            siblings,
        }
    };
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
    for message in ["second failed", "third failed", "fourth failed"] {
        workers.spawn(async move { Err(std::io::Error::other(message)) });
    }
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
    let ControllerError::JoinedOperations {
        operation: primary,
        siblings,
    } = operation.as_ref()
    else {
        panic!("expected a single drain aggregate: {error:?}");
    };
    assert!(matches!(primary.as_ref(), ControllerError::Worker(_)));
    assert_eq!(siblings.len(), 3);
    let message = error.to_string();
    for detail in [
        "first failed",
        "second failed",
        "third failed",
        "fourth failed",
    ] {
        assert_eq!(message.matches(detail).count(), 1, "{message}");
    }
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
        SyncOp::Respell { .. } => {
            preview.files_updated = checked_add(preview.files_updated, 1, "preview respelling")?;
        }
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
        SyncOp::Respell { .. } => {
            summary.files_updated = checked_add(summary.files_updated, 1, "respelling")?;
        }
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
mod tests;

#[cfg(test)]
mod finalize_tests;
