use super::*;
use crate::engine::domain::{EntryIdentity, Timestamp};
use crate::engine::namespace::{
    NamespaceParent, NamespaceSemantics, Result as NamespaceResult, SpellingLookup,
};
use crate::engine::reconcile::{EntryStream, OrderedReconciler, ReconcileItem};
use futures::future::BoxFuture;

struct NativeLookup;

impl NamespaceQualification for NativeLookup {
    fn checks_tree_spelling(&self) -> bool {
        true
    }

    fn lookup_tree_spelling<'a>(
        &'a self,
        path: &'a RelativePath,
    ) -> BoxFuture<'a, NamespaceResult<Option<SpellingLookup>>> {
        Box::pin(async move {
            // The deliberately non-fold-equivalent name distinguishes a
            // trusted endpoint lookup from inference using a Unicode key.
            Ok(
                matches!(path.as_path().to_str(), Some("z-target" | "also-target")).then(|| {
                    SpellingLookup {
                        observed: RelativePath::new("a-observed").unwrap(),
                        identity: EntryIdentity::from_bytes([1; 32]),
                    }
                }),
            )
        })
    }

    fn prove_tree_spelling<'a>(
        &'a self,
        old: &'a Entry,
        _desired: &'a RelativePath,
    ) -> BoxFuture<'a, NamespaceResult<()>> {
        Box::pin(async move {
            assert_eq!(old.path.as_path(), Path::new("a-observed"));
            Ok(())
        })
    }

    fn qualify(
        &self,
        _parent: NamespaceParent,
    ) -> BoxFuture<'_, NamespaceResult<NamespaceSemantics>> {
        Box::pin(async { Ok(NamespaceSemantics::UNSPECIFIED) })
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
        matches!(reconciler.next_planned(Some(&NativeLookup), &stop).await.unwrap(),
        Some(ReconcileItem::DestinationOnly(old)) if old.path.as_path() == Path::new("stale"))
    );
    assert!(
        matches!(reconciler.next().await.unwrap(), Some(ReconcileItem::Matched { source, destination, respell: true })
        if source.path.as_path() == Path::new("z-target") && destination.path.as_path() == Path::new("a-observed"))
    );
    assert!(reconciler.next().await.unwrap().is_none());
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
                    .next_planned(Some(&NativeLookup), &stop)
                    .await
                    .unwrap(),
                Some(ReconcileItem::Matched { respell: false, .. })
            ));
        }
        assert!(matches!(
            reconciler.next_planned(Some(&NativeLookup), &stop).await,
            Err(EngineError::Spelling { .. })
        ));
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
