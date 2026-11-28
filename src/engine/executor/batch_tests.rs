use super::*;
use crate::engine::controller::{preflight_sync, SyncController, SyncPlan};
use crate::engine::namespace::NamespacePreflight;
use crate::engine::scan::{EntryMetadataRequest, ScanRequest};
use crate::engine::scheduler::ResourceBudget;
use crate::rooted_fs::{PublicationPause, PublicationPausePoint, RootedFs};
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Duration;

async fn planned(
    source: &Path,
    destination: &Path,
    workers: usize,
) -> (
    Arc<SyncController<SyncExecutor>>,
    SyncPlan,
    RootedFs,
    RootedFs,
) {
    let source = crate::endpoint::source_root::SourceRoot::open(source.to_owned())
        .await
        .unwrap()
        .with_direct_address();
    let source_root = source.rooted();
    let (destination, namespace) =
        crate::endpoint::local::LocalEndpoint::new(destination.to_owned())
            .with_namespace_qualification()
            .await
            .unwrap();
    let destination_root = destination.rooted_fs(false).await.unwrap().as_ref().clone();
    let request = ScanRequest {
        metadata: EntryMetadataRequest {
            unix_mode: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let plan = preflight_sync(
        source.entries(request),
        destination_root.entry_stream(request),
        Default::default(),
        None,
        NamespacePreflight::new(namespace.as_ref()),
        |_| true,
    )
    .await
    .unwrap();
    let executor = SyncExecutor::new(
        EndpointPair::Local {
            source,
            destination: destination.into(),
        },
        Scheduler::new(ResourceBudget::default()).unwrap(),
    );
    (
        Arc::new(SyncController::new(
            executor,
            NonZeroUsize::new(workers).unwrap(),
        )),
        plan,
        source_root,
        destination_root,
    )
}

fn pause(
    root: &RootedFs,
    skip: usize,
    point: PublicationPausePoint,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    let (reached, ready) = tokio::sync::oneshot::channel();
    let (resume, wait) = std::sync::mpsc::channel();
    root.pause_mutation_at(
        skip,
        PublicationPause {
            point,
            reached,
            resume: wait,
        },
    );
    (ready, resume)
}

fn pair() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source");
    let destination = fixture.path().join("destination");
    std::fs::create_dir(&source).unwrap();
    std::fs::create_dir(&destination).unwrap();
    (fixture, source, destination)
}

#[tokio::test]
async fn directory_batches_count_creates_overwrites_and_general_fallbacks() {
    let (_fixture, source, destination) = pair();
    std::fs::create_dir(destination.join("a")).unwrap();
    for parent in ["a", "b"] {
        std::fs::create_dir(source.join(parent)).unwrap();
        for index in 0..70 {
            let relative = format!("{parent}/f{index:03}");
            std::fs::write(source.join(&relative), b"new content").unwrap();
            if parent == "a" && index % 2 == 0 {
                std::fs::write(destination.join(&relative), b"old").unwrap();
            }
        }
    }
    let sparse_size = 1024 * 1024;
    std::fs::File::create(source.join("b/sparse"))
        .unwrap()
        .set_len(sparse_size)
        .unwrap();
    std::os::unix::fs::symlink("f000", source.join("b/link")).unwrap();
    let (controller, plan, _, _) = planned(&source, &destination, 3).await;
    let summary = controller.execute(plan).await.unwrap();
    assert_eq!(summary.planned_operations, 144);
    assert_eq!(summary.main_operations, 143);
    assert_eq!(summary.files_created, 106);
    assert_eq!(summary.files_updated, 35);
    assert_eq!(summary.files_transferred, 141);
    assert_eq!(summary.dirs_created, 1);
    assert_eq!(summary.symlinks_created, 1);
    assert_eq!(summary.literal_bytes, 140 * 11 + sparse_size);
    assert_eq!(summary.removed_sources, 0);
    for parent in ["a", "b"] {
        for index in 0..70 {
            assert_eq!(
                std::fs::read(destination.join(format!("{parent}/f{index:03}"))).unwrap(),
                b"new content"
            );
        }
        assert!(!std::fs::read_dir(destination.join(parent))
            .unwrap()
            .any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".sy-stage")));
    }
    assert_eq!(
        std::fs::read_link(destination.join("b/link")).unwrap(),
        Path::new("f000")
    );
    assert_eq!(
        std::fs::read(destination.join("b/sparse")).unwrap(),
        vec![0; sparse_size as usize]
    );
    assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 2);
    controller.close().await.unwrap();
}

#[tokio::test]
async fn directory_batch_rejects_source_ancestry_swaps_before_and_during_read() {
    for replace_root in [false, true] {
        for before_open in [false, true] {
            let (fixture, source, destination) = pair();
            for root in [&source, &destination] {
                std::fs::create_dir(root.join("dir")).unwrap();
                for name in ["a", "b"] {
                    std::fs::write(
                        root.join("dir").join(name),
                        if root == &source {
                            b"SOURCE".as_slice()
                        } else {
                            b"OLD".as_slice()
                        },
                    )
                    .unwrap();
                }
            }
            let (controller, plan, source_root, destination_root) =
                planned(&source, &destination, 1).await;
            let (ready, resume) = if before_open {
                // Pins survive the first file; replace ancestry before opening
                // the next sibling, whose open no longer walks those pins.
                pause(
                    &destination_root,
                    0,
                    PublicationPausePoint::AfterPublication,
                )
            } else {
                pause(&source_root, 1, PublicationPausePoint::AfterSourceBinding)
            };
            let running = Arc::clone(&controller);
            let task = tokio::spawn(async move { running.execute(plan).await });
            tokio::time::timeout(Duration::from_secs(5), ready)
                .await
                .unwrap()
                .unwrap();
            let original = if replace_root {
                source.clone()
            } else {
                source.join("dir")
            };
            let moved = fixture.path().join("moved");
            std::fs::rename(&original, &moved).unwrap();
            std::fs::create_dir(&original).unwrap();
            resume.send(()).unwrap();
            assert!(task.await.unwrap().is_err());
            assert_eq!(std::fs::read(destination.join("dir/a")).unwrap(), b"SOURCE");
            assert_eq!(std::fs::read(destination.join("dir/b")).unwrap(), b"OLD");
            let held = if replace_root {
                moved.join("dir")
            } else {
                moved
            };
            assert_eq!(std::fs::read(held.join("b")).unwrap(), b"SOURCE");
            assert!(std::fs::read_dir(original).unwrap().next().is_none());
        }
    }
}

#[tokio::test]
async fn directory_batch_reports_parent_relocation_after_publication() {
    let (fixture, source, destination) = pair();
    for root in [&source, &destination] {
        std::fs::create_dir(root.join("dir")).unwrap();
    }
    std::fs::write(source.join("dir/a"), b"SOURCE").unwrap();
    let (controller, plan, _, destination_root) = planned(&source, &destination, 1).await;
    let (ready, resume) = pause(
        &destination_root,
        0,
        PublicationPausePoint::AfterPublication,
    );
    let running = Arc::clone(&controller);
    let task = tokio::spawn(async move { running.execute(plan).await });
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    std::fs::rename(destination.join("dir"), fixture.path().join("moved")).unwrap();
    std::fs::create_dir(destination.join("dir")).unwrap();
    resume.send(()).unwrap();
    let error = task.await.unwrap().unwrap_err();
    assert!(
        format!("{error:?}").contains("CommittedParentChanged"),
        "{error:?}"
    );
    assert_eq!(
        std::fs::read(fixture.path().join("moved/a")).unwrap(),
        b"SOURCE"
    );
    assert!(std::fs::read_dir(destination.join("dir"))
        .unwrap()
        .next()
        .is_none());
}

#[tokio::test]
async fn directory_batch_rejects_source_edit_after_open_and_keeps_old() {
    let (_fixture, source, destination) = pair();
    for name in ["a", "b", "c"] {
        std::fs::write(source.join(name), b"SOURCE").unwrap();
        std::fs::write(destination.join(name), b"OLD").unwrap();
    }
    let (controller, plan, source_root, _) = planned(&source, &destination, 1).await;
    let (ready, resume) = pause(&source_root, 1, PublicationPausePoint::AfterSourceBinding);
    let running = Arc::clone(&controller);
    let task = tokio::spawn(async move { running.execute(plan).await });
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    std::fs::write(source.join("b"), b"edited").unwrap();
    resume.send(()).unwrap();
    let error = task.await.unwrap().unwrap_err();
    assert!(
        matches!(&error, crate::engine::controller::ControllerError::Backend { source, .. }
        if matches!(source.downcast_ref::<ExecutionError>(), Some(ExecutionError::Rooted(crate::rooted_fs::RootedFsError::SourceBindingChanged(_))))),
        "{error:?}"
    );
    assert_eq!(std::fs::read(destination.join("a")).unwrap(), b"SOURCE");
    for name in ["b", "c"] {
        assert_eq!(std::fs::read(destination.join(name)).unwrap(), b"OLD");
    }
    assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 3);
}

#[tokio::test]
async fn directory_batch_rechecks_leaf_and_held_parent_before_publication() {
    for replace_parent in [false, true] {
        let (fixture, source, destination) = pair();
        std::fs::create_dir(source.join("dir")).unwrap();
        std::fs::create_dir(destination.join("dir")).unwrap();
        for name in ["a", "b"] {
            std::fs::write(source.join("dir").join(name), b"SOURCE").unwrap();
            std::fs::write(destination.join("dir").join(name), b"OLD").unwrap();
        }
        let (controller, plan, _, destination_root) = planned(&source, &destination, 1).await;
        let (ready, resume) = pause(&destination_root, 1, PublicationPausePoint::BeforeAdmission);
        let running = Arc::clone(&controller);
        let task = tokio::spawn(async move { running.execute(plan).await });
        tokio::time::timeout(Duration::from_secs(5), ready)
            .await
            .unwrap()
            .unwrap();
        if replace_parent {
            std::fs::rename(destination.join("dir"), fixture.path().join("moved")).unwrap();
            std::os::unix::fs::symlink(&source, destination.join("dir")).unwrap();
        } else {
            std::fs::write(destination.join("replacement"), b"FOREIGN").unwrap();
            std::fs::rename(destination.join("replacement"), destination.join("dir/b")).unwrap();
        }
        resume.send(()).unwrap();
        assert!(task.await.unwrap().is_err());
        assert_eq!(std::fs::read(source.join("dir/b")).unwrap(), b"SOURCE");
        if replace_parent {
            assert_eq!(
                std::fs::read(fixture.path().join("moved/a")).unwrap(),
                b"SOURCE"
            );
            assert_eq!(
                std::fs::read(fixture.path().join("moved/b")).unwrap(),
                b"OLD"
            );
        } else {
            assert_eq!(std::fs::read(destination.join("dir/a")).unwrap(), b"SOURCE");
            assert_eq!(
                std::fs::read(destination.join("dir/b")).unwrap(),
                b"FOREIGN"
            );
        }
        assert!(!std::fs::read_dir(&destination).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".sy-stage")));
    }
}

#[tokio::test]
async fn directory_batch_cancellation_joins_admitted_publication_and_stops_next_file() {
    let (_fixture, source, destination) = pair();
    for name in ["a", "b"] {
        std::fs::write(source.join(name), b"SOURCE").unwrap();
    }
    let (controller, plan, _, destination_root) = planned(&source, &destination, 1).await;
    let (ready, resume) = pause(&destination_root, 0, PublicationPausePoint::AfterAdmission);
    let running = Arc::clone(&controller);
    let task = tokio::spawn(async move { running.execute(plan).await });
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let closing = controller.close();
    tokio::pin!(closing);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut closing)
            .await
            .is_err(),
        "close returned before admitted native work joined"
    );
    resume.send(()).unwrap();
    assert!(closing.await.is_err());
    assert_eq!(std::fs::read(destination.join("a")).unwrap(), b"SOURCE");
    assert!(!destination.join("b").exists());
    assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
}

#[tokio::test]
async fn directory_batch_rejects_a_source_leaf_replaced_before_its_open() {
    let (_fixture, source, destination) = pair();
    for name in ["a", "b"] {
        std::fs::write(source.join(name), b"SOURCE").unwrap();
    }
    let (controller, plan, _, destination_root) = planned(&source, &destination, 1).await;
    let (ready, resume) = pause(
        &destination_root,
        0,
        PublicationPausePoint::AfterPublication,
    );
    let running = Arc::clone(&controller);
    let task = tokio::spawn(async move { running.execute(plan).await });
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    std::fs::remove_file(source.join("b")).unwrap();
    std::os::unix::fs::symlink("a", source.join("b")).unwrap();
    resume.send(()).unwrap();
    let error = task.await.unwrap().unwrap_err();
    assert!(
        matches!(&error, crate::engine::controller::ControllerError::Backend { source, .. }
        if matches!(source.downcast_ref::<ExecutionError>(), Some(ExecutionError::Rooted(crate::rooted_fs::RootedFsError::SourceBindingChanged(_))))),
        "{error:?}"
    );
    assert_eq!(std::fs::read(destination.join("a")).unwrap(), b"SOURCE");
    assert!(!destination.join("b").exists());
    assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
}

#[tokio::test]
async fn fresh_large_copy_rejects_source_change_after_copy_before_publication() {
    let (_fixture, source, destination) = pair();
    let content = vec![17; 256 * 1024];
    for name in ["a", "b"] {
        std::fs::write(source.join(name), &content).unwrap();
    }
    let (controller, plan, _, destination_root) = planned(&source, &destination, 1).await;
    let (ready, resume) = pause(&destination_root, 0, PublicationPausePoint::AfterFreshCopy);
    let running = Arc::clone(&controller);
    let task = tokio::spawn(async move { running.execute(plan).await });
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    // Runs after clonefileat/FICLONE or the byte fallback, inside the SAME
    // source version bracket. No prepared stage may escape that failure.
    std::fs::write(source.join("a"), vec![19; content.len()]).unwrap();
    resume.send(()).unwrap();
    let error = task.await.unwrap().unwrap_err();
    assert!(
        error.to_string().contains("SOURCE")
            || format!("{error:?}").contains("SourceBindingChanged"),
        "{error:?}"
    );
    assert!(!destination.join("a").exists());
    assert!(!destination.join("b").exists());
    assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 0);
    controller.close().await.unwrap();
}
