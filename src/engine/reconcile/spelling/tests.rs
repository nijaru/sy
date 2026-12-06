use super::*;
use crate::engine::domain::{EntryIdentity, Timestamp};
use crate::engine::namespace::{
    NamespaceParent, NamespaceSemantics, Result as NamespaceResult, SpellingLookup,
};
use crate::engine::reconcile::{EntryStream, OrderedReconciler, ReconcileItem};
use futures::future::BoxFuture;

struct NativeLookup;

const SPELLING: Option<SpellingScope<'static>> = Some(SpellingScope {
    qualification: &NativeLookup,
    protect_retained: true,
});

impl NamespaceQualification for NativeLookup {
    fn checks_tree_spelling(&self) -> bool {
        true
    }

    fn lookup_tree_spelling<'a>(
        &'a self,
        path: &'a RelativePath,
    ) -> BoxFuture<'a, NamespaceResult<Option<SpellingLookup>>> {
        Box::pin(async move {
            if path.as_path() == Path::new("late-exact") {
                return Ok(Some(SpellingLookup {
                    observed: path.clone(),
                    identity: EntryIdentity::from_bytes([3; 32]),
                }));
            }
            // The deliberately non-fold-equivalent name distinguishes a
            // trusted endpoint lookup from inference using a Unicode key.
            Ok(path
                .as_path()
                .to_str()
                .is_some_and(|name| {
                    name.starts_with("z-target") || matches!(name, "also-target" | "A-OBSERVED")
                })
                .then(|| SpellingLookup {
                    observed: RelativePath::new("a-observed").unwrap(),
                    identity: EntryIdentity::from_bytes([1; 32]),
                }))
        })
    }

    fn prove_tree_spelling<'a>(
        &'a self,
        old: &'a RelativePath,
        _desired: &'a RelativePath,
        expected: EntryIdentity,
    ) -> BoxFuture<'a, NamespaceResult<()>> {
        Box::pin(async move {
            assert_eq!(old.as_path(), Path::new("a-observed"));
            assert_eq!(expected, EntryIdentity::from_bytes([1; 32]));
            Ok(())
        })
    }

    fn qualify(
        &self,
        _parent: NamespaceParent,
    ) -> BoxFuture<'_, NamespaceResult<NamespaceSemantics>> {
        Box::pin(async { Ok(NamespaceSemantics::CASE_AND_NORMALIZATION_FOLDED) })
    }

    fn validate_backup_address(&self, _path: RelativePath) -> BoxFuture<'_, NamespaceResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn seal(&self) -> BoxFuture<'_, NamespaceResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

fn file(path: &str, id: u8) -> Entry {
    let mut entry = Entry::file(RelativePath::new(path).unwrap(), 2, Timestamp::UNIX_EPOCH);
    entry.identity = Some(EntryIdentity::from_bytes([id; 32]));
    entry
}

fn stream(entries: Vec<Entry>) -> EntryStream {
    EntryStream::new(futures::stream::iter(entries.into_iter().map(Ok)))
}

#[tokio::test]
async fn suppresses_early_old_and_keeps_unrelated_extra_in_logical_order() {
    let mut reconciler = OrderedReconciler::new(
        stream(vec![file("z-target", 4)]),
        stream(vec![file("a-observed", 1), file("stale", 2)]),
    );
    let stop = super::super::super::controller::PreflightStop::default();
    assert!(
        matches!(reconciler.next_planned(SPELLING, &stop, &mut |_| true).await.unwrap(),
        Some(ReconcileItem::DestinationOnly(old)) if old.path.as_path() == Path::new("stale"))
    );
    assert!(
        matches!(reconciler.next().await.unwrap(), Some(ReconcileItem::Matched { source, destination, respell: true })
        if source.path.as_path() == Path::new("z-target") && destination.path.as_path() == Path::new("a-observed"))
    );
    assert!(reconciler.next().await.unwrap().is_none());
}

#[tokio::test]
async fn exact_native_hit_for_unmatched_source_is_a_late_destination_entry() {
    let mut reconciler = OrderedReconciler::new(
        stream(vec![file("late-exact", 2)]),
        stream(vec![file("a-observed", 1)]),
    );
    let stop = super::super::super::controller::PreflightStop::default();
    assert!(matches!(
        reconciler.next_planned(SPELLING, &stop, &mut |_| true).await,
        Err(EngineError::LateDestinationEntry(path)) if path.as_path() == Path::new("late-exact")
    ));
}

#[tokio::test]
async fn rejects_two_source_claimants_including_an_exact_one() {
    for first in ["a-observed", "also-target"] {
        let mut reconciler = OrderedReconciler::new(
            stream(vec![file(first, 4), file("z-target", 5)]),
            stream(vec![file("a-observed", 1)]),
        );
        let stop = super::super::super::controller::PreflightStop::default();
        if first == "a-observed" {
            assert!(matches!(
                reconciler
                    .next_planned(SPELLING, &stop, &mut |_| true)
                    .await
                    .unwrap(),
                Some(ReconcileItem::Matched { respell: false, .. })
            ));
        }
        assert!(matches!(
            reconciler
                .next_planned(SPELLING, &stop, &mut |_| true)
                .await,
            Err(EngineError::Spelling { .. })
        ));
    }
}

#[tokio::test]
async fn a_size_excluded_alias_does_not_conflict_with_an_exact_match() {
    use crate::engine::controller::{preflight_sync_scoped, ControllerError};
    use crate::engine::delete_plan::{DeleteLimit, DeletePolicy};
    use crate::engine::namespace::NamespacePreflight;

    for minimum in [1, 2] {
        let mut alias = file("z-target", 5);
        alias.size = 1;
        let plan = preflight_sync_scoped(
            stream(vec![file("a-observed", 4), alias]),
            stream(vec![file("a-observed", 1)]),
            Default::default(),
            Some(DeletePolicy {
                limit: DeleteLimit::Count(0),
                force: false,
            }),
            NamespacePreflight::new(&NativeLookup).with_tree_spelling(true),
            |entry| entry.size >= minimum,
            |_| true,
        )
        .await;
        if minimum == 1 {
            assert!(matches!(
                plan,
                Err(ControllerError::Reconcile(EngineError::Spelling { .. }))
            ));
        } else {
            assert!(plan.is_ok(), "excluded alias must not claim an exact match");
        }
    }
}

#[tokio::test]
async fn protection_only_alias_does_not_claim_an_exact_match() {
    use crate::engine::controller::preflight_sync_scoped;
    use crate::engine::delete_plan::{DeleteLimit, DeletePolicy};
    use crate::engine::domain::EntryKind;
    use crate::engine::namespace::NamespacePreflight;

    let plan = preflight_sync_scoped(
        stream(vec![
            Entry::protected(
                RelativePath::new("A-OBSERVED").unwrap(),
                EntryKind::Directory,
            ),
            file("a-observed", 4),
        ]),
        stream(vec![file("a-observed", 1)]),
        Default::default(),
        Some(DeletePolicy {
            limit: DeleteLimit::Count(0),
            force: false,
        }),
        NamespacePreflight::new(&NativeLookup).with_tree_spelling(true),
        |entry| {
            assert!(!entry.is_protected());
            true
        },
        |_| true,
    )
    .await
    .unwrap();
    assert_eq!(plan.delete_candidates(), 0);
}

#[tokio::test]
async fn without_native_lookup_retention_still_checks_folding_collisions() {
    use crate::engine::controller::{preflight_sync_scoped, ControllerError};
    use crate::engine::delete_plan::{DeleteLimit, DeletePolicy};
    use crate::engine::domain::EntryKind;
    use crate::engine::namespace::NamespacePreflight;

    for pruned in [false, true] {
        let source = if pruned {
            Entry::protected(
                RelativePath::new("A-OBSERVED").unwrap(),
                EntryKind::Directory,
            )
        } else {
            file("A-OBSERVED", 4)
        };
        let result = preflight_sync_scoped(
            stream(vec![source]),
            stream(vec![file("a-observed", 1)]),
            Default::default(),
            Some(DeletePolicy {
                limit: DeleteLimit::Count(1),
                force: false,
            }),
            NamespacePreflight::new(&NativeLookup),
            |_| false,
            |_| true,
        )
        .await;
        assert!(matches!(result, Err(ControllerError::Namespace(_))));
    }
}

#[tokio::test]
async fn excluded_aliases_of_an_exact_pair_replay_selection_past_the_spill_threshold() {
    let stop = super::super::super::controller::PreflightStop::default();
    let mut source = vec![file("a-observed", 1)];
    // The unselected paths alone exceed the capture's 256 KiB resident budget.
    let name = "a".repeat(240);
    source.extend((0..2048).map(|number| file(&format!("z-target-{number:04}-{name}"), 2)));
    let mut reconciler = OrderedReconciler::new(
        stream(source),
        stream(vec![file("a-observed", 1), file("unrelated", 3)]),
    );
    let mut visits = 0;
    let mut select = |entry: &Entry| {
        visits += 1;
        entry.path.as_path() == Path::new("a-observed")
    };
    let mut retained = 0;
    while let Some(item) = reconciler
        .next_planned(SPELLING, &stop, &mut select)
        .await
        .unwrap()
    {
        match item {
            ReconcileItem::SourceOnly { source, .. } => {
                assert!(!reconciler
                    .source_in_scope(&source, &mut select)
                    .await
                    .unwrap());
                retained += 1;
            }
            ReconcileItem::Matched {
                source,
                respell: false,
                ..
            } => {
                assert!(reconciler
                    .source_in_scope(&source, &mut select)
                    .await
                    .unwrap());
            }
            ReconcileItem::DestinationOnly(old) => {
                assert_eq!(old.path.as_path(), Path::new("unrelated"))
            }
            other => panic!("unexpected item: {other:?}"),
        }
    }
    assert_eq!(retained, 2048);
    assert_eq!(visits, retained + 1);
}

#[tokio::test]
async fn only_the_selected_alias_claims_old_in_either_order() {
    let stop = super::super::super::controller::PreflightStop::default();
    for desired in ["also-target", "z-target"] {
        let mut reconciler = OrderedReconciler::new(
            stream(vec![file("also-target", 4), file("z-target", 5)]),
            stream(vec![file("a-observed", 1)]),
        );
        let mut visited = Vec::new();
        let mut select = |entry: &Entry| {
            visited.push(entry.path.clone());
            entry.path.as_path() == Path::new(desired)
        };
        for path in ["also-target", "z-target"] {
            let item = reconciler
                .next_planned(SPELLING, &stop, &mut select)
                .await
                .unwrap()
                .unwrap();
            let source = match item {
                ReconcileItem::Matched {
                    source,
                    destination,
                    respell: true,
                } => {
                    assert_eq!(path, desired);
                    assert_eq!(destination.path.as_path(), Path::new("a-observed"));
                    source
                }
                ReconcileItem::SourceOnly { source, .. } => {
                    assert_ne!(path, desired);
                    source
                }
                other => panic!("unexpected reconciled item: {other:?}"),
            };
            assert_eq!(source.path.as_path(), Path::new(path));
            assert_eq!(
                reconciler
                    .source_in_scope(&source, &mut select)
                    .await
                    .unwrap(),
                path == desired
            );
        }
        assert!(reconciler.next().await.unwrap().is_none());
        assert_eq!(
            visited,
            [
                RelativePath::new("also-target").unwrap(),
                RelativePath::new("z-target").unwrap()
            ]
        );
    }
}

#[test]
fn spill_round_trip_and_duplicate_name_refusal() {
    let mut index = DestinationOnlyIndex::new().unwrap();
    index.entries = tempfile::spooled_tempfile(1);
    let old = file("a-observed", 1);
    let lookup = key(&old.path);
    index.insert(&old).unwrap();
    assert!(index.entries.is_rolled());
    assert_eq!(index.read(lookup).unwrap().as_ref(), Some(&old));
    index.insert(&old).unwrap();
    assert_eq!(index.read(lookup).unwrap(), None);
}
