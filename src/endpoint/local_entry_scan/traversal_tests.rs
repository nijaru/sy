use super::*;

#[cfg(unix)]
#[test]
fn truncated_sorted_source_run_is_an_error_before_any_entry_is_emitted() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("original"), b"source").unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let rooted = runtime
        .block_on(crate::rooted_fs::RootedFs::open(root.path().into()))
        .unwrap();
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    crate::engine::scan_sort::truncate_next_sorted_run();
    assert!(walk_tree_rooted(
        &rooted,
        ScanRequest::default(),
        &sender,
        SortBudget::default(),
        &crate::filter::FilterEngine::new(),
    )
    .is_err());
    assert!(receiver.try_recv().is_err());
    assert_eq!(
        std::fs::read(root.path().join("original")).unwrap(),
        b"source"
    );
}

#[cfg(windows)]
#[test]
fn windows_link_identity_respects_follow_policy_and_detects_cycles() {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    let root = tempfile::TempDir::new().unwrap();
    let directory = root.path().join("directory");
    let alias = root.path().join("alias");
    let dangling = root.path().join("dangling");
    std::fs::create_dir(&directory).unwrap();
    // This test requires Windows Developer Mode or symlink privilege.
    symlink_dir(&directory, &alias).unwrap();
    symlink_file(root.path().join("absent"), &dangling).unwrap();
    let link_metadata = std::fs::symlink_metadata(&alias).unwrap();
    let target_metadata = std::fs::metadata(&alias).unwrap();
    assert!(
        path_identity(&alias, &link_metadata, false).unwrap()
            != path_identity(&directory, &target_metadata, false).unwrap()
    );
    assert!(
        path_identity(&alias, &target_metadata, true).unwrap()
            == path_identity(&directory, &target_metadata, true).unwrap()
    );
    let dangling_metadata = std::fs::symlink_metadata(&dangling).unwrap();
    assert!(path_identity(&dangling, &dangling_metadata, false).is_ok());
    let (sender, mut receiver) = tokio::sync::mpsc::channel(16);
    walk_tree(
        root.path(),
        ScanRequest::default(),
        &sender,
        SortBudget::default(),
    )
    .unwrap();
    drop(sender);
    let mut entries = Vec::new();
    while let Some(entry) = receiver.blocking_recv() {
        entries.push(entry.unwrap());
    }
    assert!(entries
        .iter()
        .any(|entry| entry.path.as_path() == Path::new("dangling")
            && entry.kind == crate::engine::domain::EntryKind::Symlink));
    symlink_dir(root.path(), root.path().join("a-loop")).unwrap();
    let (sender, _receiver) = tokio::sync::mpsc::channel(16);
    assert!(matches!(
        walk_tree(
            root.path(),
            ScanRequest {
                follow_symlinks: true,
                ..ScanRequest::default()
            },
            &sender,
            SortBudget::default()
        ),
        Err(LocalScanError::SymlinkLoop(_))
    ));
}

#[cfg(unix)]
#[test]
fn reopening_validates_every_ancestor_even_when_leaf_inode_is_unchanged() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::create_dir_all(root.path().join("parent/child")).unwrap();
    let mut spool = NameSpool::new(SortBudget::default()).unwrap();
    let run = spool.sort(std::iter::empty(), || false).unwrap();
    let mut stack = Stack::new(spool.health()).unwrap();
    let mut directory = Directory::root(root.path()).unwrap();
    for (depth, name) in [None, Some("parent"), Some("child")]
        .into_iter()
        .enumerate()
    {
        if let Some(name) = name {
            directory = directory.child(OsStr::new(name), false).unwrap();
        }
        stack
            .write(
                depth,
                Frame {
                    run,
                    device: directory.identity().unwrap().0,
                    inode: directory.identity().unwrap().1,
                },
            )
            .unwrap();
    }
    drop(directory);
    std::fs::rename(root.path().join("parent"), root.path().join("old")).unwrap();
    std::fs::create_dir(root.path().join("parent")).unwrap();
    std::fs::rename(
        root.path().join("old/child"),
        root.path().join("parent/child"),
    )
    .unwrap();
    assert!(matches!(
        reopen(
            root.path(),
            Path::new("parent/child"),
            false,
            &mut stack,
            None
        ),
        Err(LocalScanError::DirectoryChanged(_))
    ));
    std::fs::remove_dir_all(root.path().join("parent")).unwrap();
    std::os::unix::fs::symlink(root.path().join("old"), root.path().join("parent")).unwrap();
    assert!(reopen(
        root.path(),
        Path::new("parent/child"),
        false,
        &mut stack,
        None
    )
    .is_err());
}

#[cfg(unix)]
#[test]
fn rooted_scan_rejects_a_replaced_directory_before_completing() {
    use crate::rooted_fs::{RootedFs, RootedFsError};
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("source");
    let child = root.join("child");
    std::fs::create_dir_all(&child).unwrap();
    for name in ["a", "b", "c", "d"] {
        std::fs::write(child.join(name), b"original").unwrap();
    }
    let rooted = RootedFs::open_local_source_blocking(root).unwrap();
    // One buffered entry prevents the scan from exhausting the held child
    // before we replace its name. No timing assumption or test hook needed.
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    let worker = std::thread::spawn(move || {
        walk_tree_rooted(
            &rooted,
            ScanRequest::default(),
            &sender,
            SortBudget::default(),
            &crate::filter::FilterEngine::new(),
        )
    });
    for path in ["child", "child/a"] {
        let entry = receiver.blocking_recv().unwrap().unwrap();
        assert_eq!(entry.path.as_path(), Path::new(path));
    }
    std::fs::rename(&child, fixture.path().join("original")).unwrap();
    std::fs::create_dir(&child).unwrap();
    std::fs::write(child.join("replacement"), b"late").unwrap();
    while let Some(entry) = receiver.blocking_recv() {
        assert_ne!(
            entry.unwrap().path.as_path(),
            Path::new("child/replacement")
        );
    }
    let Err(LocalScanError::Walk(error)) = worker.join().unwrap() else {
        panic!("a displaced source directory must fail the scan");
    };
    assert!(matches!(
        error.get_ref().and_then(|e| e.downcast_ref::<RootedFsError>()),
        Some(RootedFsError::SourceBindingChanged(path)) if path == Path::new("child")
    ));
}

#[cfg(unix)]
#[test]
fn parallel_direct_source_matches_sequential_with_rules_links_and_depth_limits() {
    let root = tempfile::tempdir().unwrap();
    crate::engine::scan_prefetch::tests::tree(root.path());
    let mut rooted =
        crate::rooted_fs::RootedFs::open_local_source_blocking(root.path().into()).unwrap();
    rooted.use_direct_source_address();
    for respect_gitignore in [false, true] {
        for max_depth in [None, Some(1), Some(2), Some(3)] {
            let request = ScanRequest {
                respect_gitignore,
                max_depth,
                ..Default::default()
            };
            let scan = |budget| {
                let (sender, mut receiver) = tokio::sync::mpsc::channel(2048);
                walk_tree_rooted(
                    &rooted,
                    request,
                    &sender,
                    budget,
                    &crate::filter::FilterEngine::new(),
                )
                .unwrap();
                drop(sender);
                let mut entries = Vec::new();
                while let Some(entry) = receiver.blocking_recv() {
                    entries.push(entry.unwrap());
                }
                entries
            };
            assert_eq!(
                scan(SortBudget::default()),
                scan(SortBudget {
                    bytes: 90,
                    records: 3,
                    fan_in: 2
                })
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn parallel_source_and_destination_scans_keep_constant_fds_at_depth() {
    use futures::StreamExt;
    if let Some(path) = std::env::var_os("SY_TEST_PARALLEL_SCAN_ROOT") {
        let root = PathBuf::from(path);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let source = crate::endpoint::source_root::SourceRoot::open(root.clone())
                .await
                .unwrap()
                .with_direct_address();
            let destination = crate::rooted_fs::RootedFs::open(root).await.unwrap();
            for mut entries in [
                source.entries(ScanRequest::default()),
                destination.entry_stream(ScanRequest::default()),
            ] {
                let mut count = 0;
                while let Some(entry) = entries.next().await {
                    entry.unwrap();
                    count += 1;
                }
                entries.close().await.unwrap();
                assert_eq!(count, 180 * 2 + 145);
            }
            // Also cancel after a parallel batch has been produced.
            for mut entries in [
                source.entries(ScanRequest::default()),
                destination.entry_stream(ScanRequest::default()),
            ] {
                for _ in 0..200 {
                    entries.next().await.unwrap().unwrap();
                }
                entries.close().await.unwrap();
            }
        });
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let mut directory = root.path().to_owned();
    for _ in 0..180 {
        std::fs::create_dir(directory.join("a")).unwrap();
        std::fs::write(directory.join("z"), b"sibling").unwrap();
        directory.push("a");
    }
    for index in 0..145 {
        std::fs::write(directory.join(format!("f{index:03}")), b"leaf").unwrap();
    }
    let scratch = tempfile::tempdir().unwrap();
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "endpoint::local_entry_scan::traversal::tests::parallel_source_and_destination_scans_keep_constant_fds_at_depth"])
        .env("SY_TEST_PARALLEL_SCAN_ROOT", root.path()).env("TMPDIR", scratch.path());
    use std::os::unix::process::CommandExt;
    // SAFETY: this hook uses only async-signal-safe resource syscalls and stack
    // storage. It changes only the isolated child process's descriptor ceiling.
    unsafe {
        command.pre_exec(|| {
            let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
            if libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut limit = limit.assume_init();
            limit.rlim_cur = limit.rlim_cur.min(32);
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0);
}
