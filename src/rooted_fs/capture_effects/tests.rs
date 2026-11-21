use super::*;
use crate::endpoint::local::LocalEndpoint;
use crate::endpoint::source_capture::SourceCapture;
use crate::endpoint::source_root::SourceRoot;
use crate::endpoint::{Endpoint, ExpectedDestination};
use crate::engine::domain::{Entry, RelativePath};
use futures::TryStreamExt;
use std::io::Read;
use std::time::Duration;

struct Fixture {
    _directory: tempfile::TempDir,
    source: SourceRoot,
    candidate: Entry,
    destination: LocalEndpoint,
}

impl Fixture {
    async fn new(output_alias: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let source_path = directory.path().join("source");
        let destination_path = directory.path().join("destination");
        std::fs::create_dir(&source_path).unwrap();
        std::fs::create_dir(&destination_path).unwrap();
        std::fs::write(source_path.join("file"), b"original").unwrap();
        xattr::set(source_path.join("file"), "user.sy-readonly", b"available").unwrap();
        if output_alias {
            std::fs::hard_link(source_path.join("file"), destination_path.join("output")).unwrap();
        } else {
            std::fs::write(destination_path.join("output"), b"old output").unwrap();
        }
        std::fs::hard_link(source_path.join("file"), destination_path.join("backup")).unwrap();
        let source = SourceRoot::open(source_path).await.unwrap();
        let candidate = source
            .entries(Default::default())
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .pop()
            .unwrap();
        let effects = crate::rooted_fs::local_source_effects::LocalSourceEffects::seal(&source)
            .await
            .unwrap();
        let (destination, namespace) = LocalEndpoint::new(destination_path)
            .with_namespace_qualification()
            .await
            .unwrap();
        namespace
            .qualify(crate::engine::namespace::NamespaceParent::Root)
            .await
            .unwrap();
        namespace.seal().await.unwrap();
        let destination = destination
            .with_local_source_effects(effects)
            .await
            .unwrap();
        Self {
            _directory: directory,
            source,
            candidate,
            destination,
        }
    }

    async fn capture(&self) -> crate::endpoint::io::NativeSource {
        SourceCapture::open_candidate(
            self.source.clone(),
            self.candidate.clone(),
            Default::default(),
        )
        .await
        .unwrap()
        .into_native_parts()
        .0
    }
}

fn runtime() -> tokio::runtime::Runtime {
    // A waiting publication must not occupy the sole native worker needed by
    // future SOURCE chunks or private-stage writes.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
}

#[test]
fn shared_inputs_and_private_staging_progress_before_waiting_publication() {
    runtime().block_on(async {
        let fixture = Fixture::new(true).await;
        let first = fixture.capture().await;
        let second = tokio::time::timeout(Duration::from_secs(5), fixture.capture())
            .await
            .unwrap();
        let mut writer = tokio::time::timeout(
            Duration::from_secs(5),
            fixture.destination.begin_write(
                std::path::Path::new("output"),
                ExpectedDestination::SnapshotAtOpen,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        writer.write(b"prepared").await.unwrap();
        writer.prepare_publication().await.unwrap();
        let mut publication = Box::pin(writer.commit());
        assert!(futures::poll!(&mut publication).is_pending());
        let (first, bytes) = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                first.read(|mut file| {
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes)?;
                    Ok(bytes)
                })
            }),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(bytes, b"original");
        first.finish().unwrap();
        assert!(
            futures::poll!(&mut publication).is_pending(),
            "publication crossed a second active input"
        );
        second.finish().unwrap();
        tokio::time::timeout(Duration::from_secs(5), publication)
            .await
            .unwrap()
            .unwrap()
            .finalize(None)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(fixture.source.path().join("file")).unwrap(),
            b"original"
        );
        assert_eq!(
            std::fs::read(fixture.destination.root().join("output")).unwrap(),
            b"prepared"
        );
        // Our completed alias retirement changes ctime/nlink before this next
        // opening; it must not become an obsolete run-long DATA veto.
        fixture.capture().await.finish().unwrap();
    });
}

#[test]
fn backup_retirement_waits_before_dispatch_without_blocking_future_input_chunks() {
    runtime().block_on(async {
        let fixture = Fixture::new(false).await;
        let input = fixture.capture().await;
        let destination = fixture.destination.rooted_fs(false).await.unwrap();
        let output = RelativePath::new("output").unwrap();
        let (_, expected) = destination
            .path_identity_blocking(&output)
            .unwrap()
            .unwrap();
        let role = crate::endpoint::destination::Destination::Native(&fixture.destination);
        let mut backup = Box::pin(role.backup_file(
            &output,
            expected,
            crate::engine::backup::BackupAddress::Main(RelativePath::new("backup").unwrap()),
            None,
            None,
        ));
        assert!(futures::poll!(&mut backup).is_pending());
        let input = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                let (input, bytes) = input.read(|mut file| {
                    let mut bytes = Vec::new();
                    file.read_to_end(&mut bytes)?;
                    Ok(bytes)
                })?;
                assert_eq!(bytes, b"original");
                Ok::<_, crate::error::SyncError>(input)
            }),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        input.finish().unwrap();
        tokio::time::timeout(Duration::from_secs(5), backup)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            std::fs::read(fixture.destination.root().join("backup")).unwrap(),
            b"old output"
        );
        fixture.capture().await.finish().unwrap();
    });
}

#[test]
fn cancelled_capture_awaiter_does_not_release_executing_worker_admission() {
    runtime().block_on(async {
        let fixture = Fixture::new(true).await;
        let rooted = fixture.source.rooted();
        let (reached, waiting) = tokio::sync::oneshot::channel();
        let (resume, resumed) = std::sync::mpsc::channel();
        rooted.pause_mutation_at(
            0,
            PublicationPause {
                point: PublicationPausePoint::AfterSourceBinding,
                reached,
                resume: resumed,
            },
        );
        let capture = tokio::spawn(SourceCapture::open_candidate(
            fixture.source.clone(),
            fixture.candidate,
            Default::default(),
        ));
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        capture.abort();
        assert!(capture.await.unwrap_err().is_cancelled());
        let destination = fixture.destination.rooted_fs(false).await.unwrap();
        let mut effect = Box::pin(destination.admit_visible_effect());
        let admission = futures::poll!(&mut effect);
        let prematurely_admitted = admission.is_ready();
        // Always release the real native worker before asserting, even on RED.
        resume.send(()).unwrap();
        let permit = match admission {
            std::task::Poll::Ready(result) => result.unwrap(),
            std::task::Poll::Pending => tokio::time::timeout(Duration::from_secs(5), effect)
                .await
                .unwrap()
                .unwrap(),
        };
        tokio::task::spawn_blocking(|| {}).await.unwrap();
        assert!(
            !prematurely_admitted,
            "cancelled awaiter released a running capture's permit"
        );
        drop(permit);
        assert_eq!(
            std::fs::read(rooted.root_path().join("file")).unwrap(),
            b"original"
        );
    });
}

#[test]
fn cancelled_publication_awaiter_does_not_release_executing_worker_admission() {
    runtime().block_on(async {
        let fixture = Fixture::new(true).await;
        let mut writer = fixture
            .destination
            .begin_write(
                std::path::Path::new("output"),
                ExpectedDestination::SnapshotAtOpen,
            )
            .await
            .unwrap();
        writer.write(b"prepared").await.unwrap();
        writer.prepare_publication().await.unwrap();
        let destination = fixture.destination.rooted_fs(false).await.unwrap();
        let (reached, waiting) = tokio::sync::oneshot::channel();
        let (resume, resumed) = std::sync::mpsc::channel();
        destination.pause_mutation_at(
            0,
            PublicationPause {
                point: PublicationPausePoint::BeforeAdmission,
                reached,
                resume: resumed,
            },
        );
        let publication = tokio::spawn(writer.commit());
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        publication.abort();
        assert!(publication.await.unwrap_err().is_cancelled());
        let source = fixture.source.rooted();
        let mut capture = Box::pin(source.admit_source_capture());
        let admission = futures::poll!(&mut capture);
        let prematurely_admitted = admission.is_ready();
        resume.send(()).unwrap();
        let permit = match admission {
            std::task::Poll::Ready(result) => result.unwrap(),
            std::task::Poll::Pending => tokio::time::timeout(Duration::from_secs(5), capture)
                .await
                .unwrap()
                .unwrap(),
        };
        tokio::task::spawn_blocking(|| {}).await.unwrap();
        assert!(
            !prematurely_admitted,
            "cancelled awaiter released a running effect's permit"
        );
        drop(permit);
        assert_eq!(
            std::fs::read(fixture.destination.root().join("output")).unwrap(),
            b"original"
        );
        assert_eq!(
            std::fs::read(source.root_path().join("file")).unwrap(),
            b"original"
        );
    });
}

#[tokio::test]
async fn pending_effect_is_fair_and_cutoff_wakes_both_admission_directions() {
    let fixture = Fixture::new(true).await;
    let source = fixture.source.rooted();
    let destination = fixture.destination.rooted_fs(false).await.unwrap();
    let first = source.admit_source_capture().await.unwrap();
    let mut effect = Box::pin(destination.admit_visible_effect());
    assert!(futures::poll!(&mut effect).is_pending());
    let mut next = Box::pin(source.admit_source_capture());
    assert!(
        futures::poll!(&mut next).is_pending(),
        "later reader overtook queued publication"
    );
    drop(first);
    assert!(futures::poll!(&mut next).is_pending());
    let exclusive = effect.await.unwrap();
    assert!(futures::poll!(&mut next).is_pending());
    drop(exclusive);
    drop(next.await.unwrap());

    for held_reader in [false, true] {
        let admission = Arc::new(PublicationAdmission::default());
        let mut source = source.clone();
        source.bind_run_mutations(admission.clone());
        let mut destination = destination.as_ref().clone();
        destination.bind_run_mutations(admission.clone());
        if held_reader {
            let active = source.admit_source_capture().await.unwrap();
            let mut pending = Box::pin(destination.admit_visible_effect());
            assert!(futures::poll!(&mut pending).is_pending());
            admission.close();
            assert!(matches!(pending.await, Err(RootedFsError::CommitCancelled)));
            drop(active);
        } else {
            let active = destination.admit_visible_effect().await.unwrap();
            let mut pending = Box::pin(source.admit_source_capture());
            assert!(futures::poll!(&mut pending).is_pending());
            admission.close();
            assert!(matches!(pending.await, Err(RootedFsError::CommitCancelled)));
            drop(active);
        }
        assert!(matches!(
            source.admit_source_capture().await,
            Err(RootedFsError::CommitCancelled)
        ));
        assert!(matches!(
            destination.admit_visible_effect().await,
            Err(RootedFsError::CommitCancelled)
        ));
        // Inspecting a retained SOURCE is not admission of new sync work.
        let observer = SourceRoot::from_rooted(source).unwrap().endpoint();
        assert!(observer
            .read_xattrs(std::path::Path::new("file"))
            .await
            .unwrap()
            .iter()
            .any(|(name, value)| name == "user.sy-readonly" && value == b"available"));
    }
}
