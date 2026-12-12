use super::domain::{Entry, RelativePath, SyncScope};
use futures::StreamExt;
use std::error::Error as StdError;
use std::fmt;

mod spelling;
use spelling::SpellingMatches;

pub type BoxError = Box<dyn StdError + Send + Sync + 'static>;
pub use super::entry_stream::EntryStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Source,
    Destination,
}

impl fmt::Display for Side {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source => formatter.write_str("source"),
            Self::Destination => formatter.write_str("destination"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("{side} entry stream failed")]
    Endpoint {
        side: Side,
        #[source]
        source: BoxError,
    },

    #[error("{side} entry stream is not strictly ordered: {current} followed {previous}")]
    EntryOrder {
        side: Side,
        previous: RelativePath,
        current: RelativePath,
    },

    #[error("both entry streams failed to drain (source: {source_error}; destination: {destination_error})")]
    DrainBoth {
        source_error: BoxError,
        destination_error: BoxError,
    },

    #[error("destination spelling preflight failed: {source}")]
    Spelling {
        #[source]
        source: BoxError,
    },

    #[error("destination entry changed after discovery: an unscanned name appeared at {0}")]
    LateDestinationEntry(RelativePath),

    #[error("engine invariant violated: {0}")]
    Invariant(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileItem {
    SourceOnly {
        source: Entry,
        destination_path: RelativePath,
    },
    Matched {
        source: Entry,
        destination: Entry,
        /// The source basename supplies the desired spelling in this tree match.
        respell: bool,
    },
    DestinationOnly(Entry),
}

struct OrderedInput {
    side: Side,
    stream: EntryStream,
    previous: Option<RelativePath>,
    selected: Option<RelativePath>,
}

impl OrderedInput {
    fn new(side: Side, stream: EntryStream, selected: Option<RelativePath>) -> Self {
        Self {
            side,
            stream,
            previous: None,
            selected,
        }
    }

    fn replay(&mut self, replay: EntryStream) {
        self.previous = None;
        self.stream.replace_with_replay(replay);
    }

    async fn next(&mut self) -> Result<Option<Entry>, EngineError> {
        let Some(entry) = self.stream.next().await else {
            return Ok(None);
        };
        let entry = entry.map_err(|source| EngineError::Endpoint {
            side: self.side,
            source,
        })?;

        if self
            .selected
            .as_ref()
            .is_some_and(|selected| *selected != entry.path)
        {
            return Err(EngineError::Invariant("entry outside selected leaf scope"));
        }
        if self.selected.is_some() && self.side == Side::Source && entry.is_directory() {
            return Err(EngineError::Invariant(
                "directory entry requires a tree scope",
            ));
        }
        if let Some(previous) = self.previous.as_ref() {
            if entry.path <= *previous {
                return Err(EngineError::EntryOrder {
                    side: self.side,
                    previous: previous.clone(),
                    current: entry.path,
                });
            }
        }
        self.previous = Some(entry.path.clone());
        Ok(Some(entry))
    }
}

#[derive(Clone, Copy)]
pub enum PlanningPhase {
    SourceDiscovery,
    DestinationDiscovery,
    Comparison,
}

type Observer = Box<dyn FnMut(PlanningPhase, &std::path::Path) + Send>;

#[derive(Clone, Copy)]
pub(super) struct SpellingScope<'a> {
    pub(super) qualification: &'a dyn super::namespace::NamespaceQualification,
    pub(super) protect_retained: bool,
}

/// Bounded-memory merge join over two strictly ordered entry streams.
///
/// The ordinary merge retains one source and one destination head. Local
/// spelling candidates can replay an ordered suffix using spillable scratch.
/// Stream ordering is validated at the endpoint boundary in both cases.
pub struct OrderedReconciler {
    source: OrderedInput,
    destination: OrderedInput,
    captured_source_parents: Option<super::namespace::ScannedParents>,
    source_head: Option<Entry>,
    destination_head: Option<Entry>,
    source_finished: bool,
    destination_finished: bool,
    scope: SyncScope,
    observe: Option<Observer>,
    stream_local_metadata: bool,
    pub(super) preflight_window: std::num::NonZeroUsize,
    spelling: Option<SpellingMatches>,
    spelling_checked: bool,
}

impl OrderedReconciler {
    pub fn new(source: EntryStream, destination: EntryStream) -> Self {
        Self::with_scope(source, destination, SyncScope::Tree)
    }

    pub fn with_scope(source: EntryStream, destination: EntryStream, scope: SyncScope) -> Self {
        let (source_path, destination_path) = match &scope {
            SyncScope::Tree => (None, None),
            SyncScope::SelectedLeaf {
                source,
                destination,
            } => (Some(source.clone()), Some(destination.clone())),
        };
        Self {
            source: OrderedInput::new(Side::Source, source, source_path),
            destination: OrderedInput::new(Side::Destination, destination, destination_path),
            captured_source_parents: None,
            source_head: None,
            destination_head: None,
            source_finished: false,
            destination_finished: false,
            scope,
            observe: None,
            stream_local_metadata: false,
            preflight_window: std::num::NonZeroUsize::MIN,
            spelling: None,
            spelling_checked: false,
        }
    }

    /// Parent hints collected while draining an already captured remote scan.
    pub(crate) fn with_source_parents(mut self, parents: super::namespace::ScannedParents) -> Self {
        self.captured_source_parents = Some(parents);
        self
    }

    pub fn with_progress(
        mut self,
        observe: impl FnMut(PlanningPhase, &std::path::Path) + Send + 'static,
    ) -> Self {
        self.observe = Some(Box::new(observe));
        self
    }

    /// Merge native scan streams without copying each entry into discovery
    /// scratch. Only use this with local producers and metadata-only planning:
    /// remote queues and content requests require completed capture instead.
    pub fn with_local_metadata_streaming(mut self, enabled: bool) -> Self {
        self.stream_local_metadata = enabled;
        self
    }

    /// Opt into concurrent, independent read-only queries after scan capture.
    #[cfg(any(feature = "ssh", test))]
    pub(crate) fn with_preflight_window(mut self, window: std::num::NonZeroUsize) -> Self {
        self.preflight_window = window;
        self
    }

    pub(crate) fn observe_comparison(&mut self, path: &std::path::Path) {
        if let Some(observe) = &mut self.observe {
            observe(PlanningPhase::Comparison, path);
        }
    }

    pub(crate) async fn capture_inputs(
        &mut self,
        needs_content: bool,
        collect_new_parents: bool,
    ) -> Result<Option<super::namespace::ScannedParents>, EngineError> {
        if self.stream_local_metadata && !needs_content {
            return Ok(None);
        }
        self.stream_local_metadata = false;
        let mut parents = collect_new_parents.then(|| {
            self.captured_source_parents
                .take()
                .unwrap_or_else(super::namespace::ScannedParents::collecting)
        });
        let observe = &mut self.observe;
        self.source
            .stream
            .capture(|entry| {
                if let Some(observe) = observe {
                    observe(PlanningPhase::SourceDiscovery, entry.path.as_path());
                }
                if let Some(parents) = &mut parents {
                    parents.observe_source_directory(entry);
                }
            })
            .await
            .map_err(|source| EngineError::Endpoint {
                side: Side::Source,
                source,
            })?;
        self.destination
            .stream
            .capture(|entry| {
                // A native destination may see arrivals after the staging
                // probe. For captured OLD the caller already checked emptiness.
                parents = None;
                if let Some(observe) = observe {
                    observe(PlanningPhase::DestinationDiscovery, entry.path.as_path());
                }
            })
            .await
            .map_err(|source| EngineError::Endpoint {
                side: Side::Destination,
                source,
            })?;
        Ok(parents)
    }

    pub(crate) fn is_selected_leaf(&self) -> bool {
        matches!(self.scope, SyncScope::SelectedLeaf { .. })
    }

    /// Drive the ordinary merge until an unmatched name could be a native
    /// alias. Previously planned exact pairs cannot participate in a remap.
    pub(super) async fn next_planned(
        &mut self,
        spelling: Option<SpellingScope<'_>>,
        stop: &super::controller::PreflightStop,
        plan_in_scope: &mut impl FnMut(&Entry) -> bool,
    ) -> Result<Option<ReconcileItem>, EngineError> {
        self.fill_heads().await?;
        if let Some(spelling) = spelling {
            let qualification = spelling.qualification;
            if !self.spelling_checked && self.destination.previous.is_some() {
                if let Some(source) = &self.source_head {
                    let order = self
                        .destination_head
                        .as_ref()
                        .map_or(std::cmp::Ordering::Less, |destination| {
                            source.path.cmp(&destination.path)
                        });
                    // A source-only name that resolves to no original slot
                    // needs no replay. When OLD sorts first, a later source
                    // claimant is still possible; do not plan OLD's deletion.
                    let may_alias = match order {
                        std::cmp::Ordering::Equal => false,
                        std::cmp::Ordering::Less
                            if source.is_directory() && !spelling.protect_retained =>
                        {
                            false
                        }
                        std::cmp::Ordering::Less
                            if qualification.spelling_lookup_window().get() > 1 =>
                        {
                            true
                        }
                        std::cmp::Ordering::Less => qualification
                            .lookup_tree_spelling(&source.path)
                            .await
                            .map_err(|source| EngineError::Spelling {
                                source: source.into(),
                            })?
                            .is_some(),
                        std::cmp::Ordering::Greater => true,
                    };
                    if may_alias {
                        Box::pin(self.prepare_spelling(spelling, stop, plan_in_scope)).await?;
                    }
                }
            }
        }
        self.merge_heads()
    }

    async fn prepare_spelling(
        &mut self,
        spelling: SpellingScope<'_>,
        stop: &super::controller::PreflightStop,
        plan_in_scope: &mut impl FnMut(&Entry) -> bool,
    ) -> Result<(), EngineError> {
        self.spelling_checked = true;
        // Current heads were already observed by fill_heads. Report only
        // subsequent native discoveries, never the replay.
        let observe = self.stream_local_metadata.then_some(&mut self.observe);
        self.spelling = Some(
            SpellingMatches::prepare(
                &mut self.source,
                &mut self.destination,
                spelling,
                observe,
                stop,
                [self.source_head.take(), self.destination_head.take()],
                plan_in_scope,
            )
            .await?,
        );
        self.stream_local_metadata = false;
        self.source_finished = false;
        self.destination_finished = false;
        self.fill_heads().await
    }

    pub(super) async fn source_in_scope(
        &mut self,
        source: &Entry,
        plan_in_scope: &mut impl FnMut(&Entry) -> bool,
    ) -> Result<bool, EngineError> {
        if source.is_protected() {
            return Ok(false);
        }
        match &mut self.spelling {
            Some(spelling) => spelling.source_in_scope(source).await,
            None => Ok(plan_in_scope(source)),
        }
    }

    pub(super) async fn redundant_retention(
        &mut self,
        source: &Entry,
    ) -> Result<bool, EngineError> {
        match &mut self.spelling {
            Some(spelling) => spelling.redundant_retention(source).await,
            None => Ok(false),
        }
    }

    pub async fn next(&mut self) -> Result<Option<ReconcileItem>, EngineError> {
        self.fill_heads().await?;
        self.merge_heads()
    }

    fn merge_heads(&mut self) -> Result<Option<ReconcileItem>, EngineError> {
        match (self.source_head.as_ref(), self.destination_head.as_ref()) {
            (None, None) => Ok(None),
            (Some(_), None) => self.take_source(),
            (None, Some(_)) => Ok(self
                .destination_head
                .take()
                .map(ReconcileItem::DestinationOnly)),
            (Some(source), Some(destination)) => {
                match if matches!(self.scope, SyncScope::SelectedLeaf { .. }) {
                    std::cmp::Ordering::Equal
                } else {
                    source.path.cmp(&destination.path)
                } {
                    std::cmp::Ordering::Less => self.take_source(),
                    std::cmp::Ordering::Greater => Ok(self
                        .destination_head
                        .take()
                        .map(ReconcileItem::DestinationOnly)),
                    std::cmp::Ordering::Equal => {
                        let source = self.source_head.take().ok_or(EngineError::Invariant(
                            "matched source head disappeared during reconciliation",
                        ))?;
                        let destination =
                            self.destination_head.take().ok_or(EngineError::Invariant(
                                "matched destination head disappeared during reconciliation",
                            ))?;
                        Ok(Some(ReconcileItem::Matched {
                            source,
                            destination,
                            respell: false,
                        }))
                    }
                }
            }
        }
    }

    fn take_source(&mut self) -> Result<Option<ReconcileItem>, EngineError> {
        let source = self.source_head.take().ok_or(EngineError::Invariant(
            "source head disappeared during reconciliation",
        ))?;
        if let Some(spelling) = &mut self.spelling {
            if let Some(destination) = spelling.paired_old(&source) {
                return Ok(Some(ReconcileItem::Matched {
                    source,
                    destination,
                    respell: true,
                }));
            }
        }
        let destination_path = match &self.scope {
            SyncScope::Tree => source.path.clone(),
            SyncScope::SelectedLeaf { destination, .. } => destination.clone(),
        };
        Ok(Some(ReconcileItem::SourceOnly {
            source,
            destination_path,
        }))
    }

    /// Stop both queues before awaiting either worker, including on early errors.
    pub async fn close(&mut self) -> Result<(), EngineError> {
        self.source.stream.stop();
        self.destination.stream.stop();
        self.source_head.take();
        self.destination_head.take();
        let source = self.source.stream.close().await;
        let destination = self.destination.stream.close().await;
        match (source, destination) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(source_error), Err(destination_error)) => Err(EngineError::DrainBoth {
                source_error,
                destination_error,
            }),
            (Err(source), _) => Err(EngineError::Endpoint {
                side: Side::Source,
                source,
            }),
            (_, Err(source)) => Err(EngineError::Endpoint {
                side: Side::Destination,
                source,
            }),
        }
    }

    async fn fill_heads(&mut self) -> Result<(), EngineError> {
        if self.source_head.is_none() && !self.source_finished {
            self.source_head = self.source.next().await?;
            if let (true, Some(observe), Some(entry)) = (
                self.stream_local_metadata,
                &mut self.observe,
                &self.source_head,
            ) {
                observe(PlanningPhase::SourceDiscovery, entry.path.as_path());
            }
            self.source_finished = self.source_head.is_none();
        }
        if self.destination_head.is_none() && !self.destination_finished {
            loop {
                self.destination_head = self.destination.next().await?;
                if let (Some(spelling), Some(entry)) = (&mut self.spelling, &self.destination_head)
                {
                    if spelling.suppress_old(entry) {
                        continue;
                    }
                }
                break;
            }
            if let (true, Some(observe), Some(entry)) = (
                self.stream_local_metadata,
                &mut self.observe,
                &self.destination_head,
            ) {
                observe(PlanningPhase::DestinationDiscovery, entry.path.as_path());
            }
            self.destination_finished = self.destination_head.is_none();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::domain::Timestamp;
    use futures::stream;

    fn entry(path: &str) -> Entry {
        Entry::file(RelativePath::new(path).unwrap(), 1, Timestamp::UNIX_EPOCH)
    }

    fn entries(paths: &[&str]) -> EntryStream {
        let entries = paths
            .iter()
            .map(|path| Ok::<_, BoxError>(entry(path)))
            .collect::<Vec<_>>();
        EntryStream::new(stream::iter(entries))
    }

    #[tokio::test]
    async fn merge_join_emits_all_three_relationships() {
        let mut reconciler =
            OrderedReconciler::new(entries(&["a", "c", "d"]), entries(&["b", "c", "e"]));

        assert!(matches!(
            reconciler.next().await.unwrap(),
            Some(ReconcileItem::SourceOnly { source: value, .. }) if value.path.as_path() == std::path::Path::new("a")
        ));
        assert!(matches!(
            reconciler.next().await.unwrap(),
            Some(ReconcileItem::DestinationOnly(value)) if value.path.as_path() == std::path::Path::new("b")
        ));
        assert!(matches!(
            reconciler.next().await.unwrap(),
            Some(ReconcileItem::Matched { source, destination, respell: false })
                if source.path.as_path() == std::path::Path::new("c")
                    && destination.path.as_path() == std::path::Path::new("c")
        ));
        assert!(matches!(
            reconciler.next().await.unwrap(),
            Some(ReconcileItem::SourceOnly { source: value, .. }) if value.path.as_path() == std::path::Path::new("d")
        ));
        assert!(matches!(
            reconciler.next().await.unwrap(),
            Some(ReconcileItem::DestinationOnly(value)) if value.path.as_path() == std::path::Path::new("e")
        ));
        assert!(reconciler.next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn selected_leaf_matches_logical_keys_without_renaming_physical_entries() {
        let scope = SyncScope::SelectedLeaf {
            source: RelativePath::new("original").unwrap(),
            destination: RelativePath::new("renamed").unwrap(),
        };
        let mut matched = OrderedReconciler::with_scope(
            entries(&["original"]),
            entries(&["renamed"]),
            scope.clone(),
        );
        assert!(
            matches!(matched.next().await.unwrap(), Some(ReconcileItem::Matched { source, destination, respell: false }) if source.path.as_path() == std::path::Path::new("original") && destination.path.as_path() == std::path::Path::new("renamed"))
        );
        assert!(matched.next().await.unwrap().is_none());
        let mut missing =
            OrderedReconciler::with_scope(entries(&["original"]), entries(&[]), scope.clone());
        assert!(
            matches!(missing.next().await.unwrap(), Some(ReconcileItem::SourceOnly { source, destination_path }) if source.path.as_path() == std::path::Path::new("original") && destination_path.as_path() == std::path::Path::new("renamed"))
        );
        let mut neighbor =
            OrderedReconciler::with_scope(entries(&["sibling"]), entries(&[]), scope.clone());
        assert!(matches!(
            neighbor.next().await,
            Err(EngineError::Invariant(_))
        ));
        let mut duplicates =
            OrderedReconciler::with_scope(entries(&["original", "original"]), entries(&[]), scope);
        duplicates.next().await.unwrap();
        assert!(matches!(
            duplicates.next().await,
            Err(EngineError::EntryOrder { .. })
        ));
    }

    #[tokio::test]
    async fn rejects_duplicate_source_paths() {
        let mut reconciler = OrderedReconciler::new(entries(&["a", "a"]), entries(&[]));
        assert!(matches!(
            reconciler.next().await,
            Ok(Some(ReconcileItem::SourceOnly { .. }))
        ));
        assert!(matches!(
            reconciler.next().await,
            Err(EngineError::EntryOrder {
                side: Side::Source,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn rejects_out_of_order_destination_paths() {
        let mut reconciler = OrderedReconciler::new(entries(&[]), entries(&["b", "a"]));
        assert!(matches!(
            reconciler.next().await,
            Ok(Some(ReconcileItem::DestinationOnly(_)))
        ));
        assert!(matches!(
            reconciler.next().await,
            Err(EngineError::EntryOrder {
                side: Side::Destination,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn attaches_side_to_endpoint_errors() {
        let source_error = std::io::Error::other("scan failed");
        let source = EntryStream::new(stream::iter([Err::<Entry, BoxError>(Box::new(
            source_error,
        ))]));
        let mut reconciler = OrderedReconciler::new(source, entries(&[]));
        assert!(matches!(
            reconciler.next().await,
            Err(EngineError::Endpoint {
                side: Side::Source,
                ..
            })
        ));
    }
}
