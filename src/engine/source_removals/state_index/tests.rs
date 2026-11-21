//! Native unlink integration; radix fault/structure tests live with the shared primitive.
use super::*;
use crate::endpoint::source_root::SourceRoot;
use crate::engine::domain::{Entry, RelativePath, Timestamp};
use crate::engine::source_removals::{NativeState, RemovalCause};

fn version(directory: &tempfile::TempDir, entry: &Entry) -> Option<EntryIdentity> {
    crate::endpoint::local_identity::metadata_identity(
        &std::fs::metadata(directory.path().join(entry.path.as_path())).unwrap(),
        entry.kind,
    )
}

fn observed(root: &SourceRoot, name: &str) -> Entry {
    let path = RelativePath::new(name).unwrap();
    let (kind, identity) = root
        .rooted()
        .path_identity_blocking(&path)
        .unwrap()
        .unwrap();
    let mut entry = Entry::file(path, 4, Timestamp::UNIX_EPOCH);
    entry.kind = kind;
    entry.identity = Some(identity);
    entry
}
#[tokio::test]
async fn foreign_edits_and_replacements_after_own_unlink_retain_the_remaining_alias() {
    use futures::TryStreamExt;
    for replace in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), b"same").unwrap();
        std::fs::hard_link(dir.path().join("a"), dir.path().join("b")).unwrap();
        let root = SourceRoot::open(dir.path().into()).await.unwrap();
        root.entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        let a = observed(&root, "a");
        let b = observed(&root, "b");
        let native = NativeState::new(root)
            .unwrap()
            .validate(&a, version(&dir, &a))
            .unwrap()
            .validate(&b, version(&dir, &b))
            .unwrap()
            .remove(&a)
            .unwrap();
        if replace {
            std::fs::write(dir.path().join("replacement"), b"foreign bytes").unwrap();
            std::fs::rename(dir.path().join("replacement"), dir.path().join("b")).unwrap();
        } else {
            std::fs::write(dir.path().join("b"), b"foreign bytes").unwrap();
        }
        let error = match native.remove(&b) {
            Err(error) => error,
            Ok(_) => panic!("foreign source change was accepted as an own-unlink continuation"),
        };
        assert_eq!(error.removed, 1);
        assert!(matches!(
            error.cause,
            RemovalCause::Rooted(
                crate::rooted_fs::RootedFsError::DestinationChanged(_)
                    | crate::rooted_fs::RootedFsError::SourceBindingChanged(_)
            )
        ));
        assert_eq!(
            std::fs::read(dir.path().join("b")).unwrap(),
            b"foreign bytes"
        );
        assert!(!dir.path().join("a").exists());
    }
}
#[tokio::test]
async fn native_unlink_updates_keep_original_authority_across_multiple_groups() {
    use futures::TryStreamExt;
    let dir = tempfile::tempdir().unwrap();
    for names in [["a", "b"], ["c", "d"]] {
        std::fs::write(dir.path().join(names[0]), b"same").unwrap();
        std::fs::hard_link(dir.path().join(names[0]), dir.path().join(names[1])).unwrap();
    }
    let root = SourceRoot::open(dir.path().into()).await.unwrap();
    root.entries(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let entries = ["a", "c", "b", "d"].map(|name| observed(&root, name));
    let mut native = NativeState::new(root).unwrap();
    for entry in &entries {
        native = native.validate(entry, version(&dir, entry)).unwrap();
    }
    for entry in &entries {
        native = native.remove(entry).unwrap();
    }
    assert_eq!(native.removed, 4);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
