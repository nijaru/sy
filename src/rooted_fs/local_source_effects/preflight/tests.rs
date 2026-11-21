use super::*;
use crate::endpoint::source_root::SourceRoot;
use crate::engine::namespace::NamespaceQualification;
use futures::TryStreamExt;

async fn source(path: &Path) -> (SourceRoot, LocalSourceEffects) {
    let source = SourceRoot::open(path.to_path_buf()).await.unwrap();
    source
        .entries(Default::default())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let effects = LocalSourceEffects::seal(&source).await.unwrap();
    (source, effects)
}

async fn destination(path: &Path) -> operand::DestinationRoot {
    let root = operand::BoundDestination::open(
        path.to_path_buf(),
        operand::SourceShape::Directory { basename: None },
    )
    .await
    .unwrap()
    .root;
    let (root, namespace) = root.with_namespace_qualification().await.unwrap();
    namespace.seal().await.unwrap();
    root
}

#[tokio::test]
async fn failed_backup_declaration_cannot_admit_an_earlier_pending_root() {
    let fixture = tempfile::tempdir().unwrap();
    let src = fixture.path().join("source");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("original"), b"SOURCE").unwrap();
    let (_, effects) = source(&src).await;
    let root = destination(&fixture.path().join("missing/root"))
        .await
        .with_local_source_effects(effects.clone());
    let backup = backup::BackupRoot::capture(src.clone()).await;
    let (namespace, entries) = backup.prepare().await.unwrap();
    entries.try_collect::<Vec<_>>().await.unwrap();
    namespace.seal().await.unwrap();
    let batch = EffectPreflight::new(&effects, &root, Some(&backup))
        .await
        .unwrap();
    batch
        .declare(
            EffectRoot::Main,
            RelativePath::new("new").unwrap(),
            SourceEffectKind::LeafPublication,
        )
        .await
        .unwrap();
    assert!(matches!(batch.declare(
        EffectRoot::Backup,
        RelativePath::new("original").unwrap(),
        SourceEffectKind::LeafPublication,
    ).await, Err(RootedFsError::SourceEffectUnqualified(path)) if path == Path::new("original")));
    assert!(batch.finish().await.is_err());
    assert!(matches!(
        root.acquire_local().await,
        Err(RootedFsError::SourceEffectUnqualified(_))
    ));
    assert!(!fixture.path().join("missing").exists());
    assert_eq!(std::fs::read(src.join("original")).unwrap(), b"SOURCE");
}

#[tokio::test]
async fn completed_declarations_admit_only_the_original_pending_root() {
    let fixture = tempfile::tempdir().unwrap();
    let src = fixture.path().join("source");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("original"), b"SOURCE").unwrap();
    let (_, effects) = source(&src).await;
    let path = fixture.path().join("missing/root");
    let root = destination(&path)
        .await
        .with_local_source_effects(effects.clone());
    let batch = EffectPreflight::new(&effects, &root, None).await.unwrap();
    batch
        .declare(
            EffectRoot::Main,
            RelativePath::new("new").unwrap(),
            SourceEffectKind::LeafPublication,
        )
        .await
        .unwrap();
    assert!(!path.exists());
    let unrelated_batch = EffectPreflight::new(&effects, &root, None).await.unwrap();
    assert!(
        matches!(
            unrelated_batch.finish().await,
            Err(RootedFsError::SourceEffectUnqualified(_))
        ),
        "another batch with the same SOURCE cannot complete this declaration prefix"
    );
    batch.finish().await.unwrap();
    root.acquire_local().await.unwrap();
    assert!(path.is_dir());
    assert_eq!(std::fs::read(src.join("original")).unwrap(), b"SOURCE");
}

#[tokio::test]
async fn declarations_check_directory_policy_and_operator_links_directly() {
    for operator_link in [false, true] {
        let fixture = tempfile::tempdir().unwrap();
        let ancestor = fixture.path().join("ancestor");
        let src = ancestor.join("source");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("original"), b"SOURCE").unwrap();
        let alias = fixture.path().join("operator");
        std::os::unix::fs::symlink(&src, &alias).unwrap();
        let (_, effects) = source(if operator_link { &alias } else { &src }).await;
        let root = destination(fixture.path()).await;
        let batch = EffectPreflight::new(&effects, &root, None).await.unwrap();
        batch
            .declare(
                EffectRoot::Main,
                RelativePath::new("safe").unwrap(),
                SourceEffectKind::LeafPublication,
            )
            .await
            .unwrap();
        let (path, kind) = if operator_link {
            ("operator", SourceEffectKind::SymlinkMetadata)
        } else {
            ("ancestor", SourceEffectKind::DirectoryPolicy)
        };
        assert!(
            matches!(batch.declare(EffectRoot::Main, RelativePath::new(path).unwrap(), kind).await,
            Err(RootedFsError::SourceEffectUnqualified(changed)) if changed == Path::new(path))
        );
        assert!(batch.finish().await.is_err());
        assert!(!fixture.path().join("safe").exists());
        assert_eq!(std::fs::read(src.join("original")).unwrap(), b"SOURCE");
        effects.inventory.check_all_fixture_bindings().unwrap();
    }
}

#[tokio::test]
async fn completed_preflight_cannot_lease_an_independent_parent_after_relocation() {
    let fixture = tempfile::tempdir().unwrap();
    let src = fixture.path().join("source");
    let dst = fixture.path().join("destination");
    std::fs::create_dir(&src).unwrap();
    std::fs::create_dir(&dst).unwrap();
    std::fs::write(src.join("original"), b"SOURCE").unwrap();
    let (source, effects) = source(&src).await;
    let root = destination(&dst).await;
    let parent = File::open(&dst).unwrap();
    let batch = EffectPreflight::new(&effects, &root, None).await.unwrap();
    batch
        .declare(
            EffectRoot::Main,
            RelativePath::new("new").unwrap(),
            SourceEffectKind::LeafPublication,
        )
        .await
        .unwrap();
    batch.finish().await.unwrap();
    std::fs::rename(&dst, src.join("relocated")).unwrap();
    assert!(matches!(
        effects.admit_native_effect_blocking(SourceEffect {
            kind: SourceEffectKind::LeafPublication,
            parent: parent.as_raw_fd(),
            name: OsStr::new("new"),
            object: None,
            path: Path::new("new"),
        }),
        Err(RootedFsError::SourceEffectUnqualified(_))
    ));
    source
        .rooted()
        .validate_catalogued_source_blocking(&RelativePath::new("original").unwrap())
        .unwrap();
    assert_eq!(std::fs::read_dir(src.join("relocated")).unwrap().count(), 0);
    assert_eq!(std::fs::read(src.join("original")).unwrap(), b"SOURCE");
}

#[tokio::test]
async fn cancellation_after_collection_is_terminal_and_admits_no_root() {
    let fixture = tempfile::tempdir().unwrap();
    let src = fixture.path().join("source");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("original"), b"SOURCE").unwrap();
    let (source, effects) = source(&src).await;
    let root = destination(&fixture.path().join("missing/root"))
        .await
        .with_local_source_effects(effects.clone());
    let batch = EffectPreflight::new(&effects, &root, None).await.unwrap();
    batch
        .declare(
            EffectRoot::Main,
            RelativePath::new("new").unwrap(),
            SourceEffectKind::LeafPublication,
        )
        .await
        .unwrap();
    let cancelled = source.rooted().source_run_cancellation(false).unwrap();
    cancelled.store(true, Ordering::Release);
    assert!(matches!(
        batch.finish().await,
        Err(RootedFsError::SourceCatalogueTerminal)
    ));
    cancelled.store(false, Ordering::Release);
    assert!(matches!(
        effects.inventory.check_all_fixture_bindings(),
        Err(RootedFsError::SourceCatalogueTerminal)
    ));
    assert!(root.acquire_local().await.is_err());
    assert!(!fixture.path().join("missing").exists());
}

#[tokio::test]
async fn wide_preflight_has_bounded_descriptors() {
    const CHILD: &str = "SY_TEST_EFFECT_PREFLIGHT_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let fixture = tempfile::tempdir().unwrap();
        let src = fixture.path().join("source");
        let dst = fixture.path().join("destination");
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&dst).unwrap();
        std::fs::write(src.join("original"), b"SOURCE").unwrap();
        let (_, effects) = source(&src).await;
        let root = destination(&dst).await;
        let batch = EffectPreflight::new(&effects, &root, None).await.unwrap();
        for index in 0..1200 {
            batch
                .declare(
                    EffectRoot::Main,
                    RelativePath::new(format!("new{index:04}")).unwrap(),
                    SourceEffectKind::LeafPublication,
                )
                .await
                .unwrap();
        }
        batch.finish().await.unwrap();
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 0);
        assert_eq!(std::fs::read(src.join("original")).unwrap(), b"SOURCE");
        return;
    }
    use std::os::unix::process::CommandExt;
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child.args(["--exact", "rooted_fs::local_source_effects::preflight::tests::wide_preflight_has_bounded_descriptors"])
        .env(CHILD, "1");
    // SAFETY: only async-signal-safe syscalls and stack data after fork.
    unsafe {
        child.pre_exec(|| {
            let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
            if libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut limit = limit.assume_init();
            limit.rlim_cur = limit.rlim_cur.min(32);
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = child.output().unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
